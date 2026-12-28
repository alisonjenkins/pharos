//! /Items and /Library item-browsing routes.
//!
//! Phase-1 scope: list, get-by-id, per-user list, virtual-folders summary.
//! Phase-2 scope (this file): SearchTerm + IncludeItemTypes filters,
//! SortBy / SortOrder. Filtering is in-memory after `MediaStore::list()`
//! today — moves to SQL-side once library sizes warrant it.

use crate::api::jellyfin::ci_query::CiQuery;
use crate::services::library::{
    visible_entity, visible_entity_rows, EntityKind, EntityView, ItemQuery, KindFilter,
};
use crate::services::playback::{self, PlaybackSwitches};
use crate::{
    api::jellyfin::{
        auth_extractor::AuthUser,
        device_profile::{Decision, DeviceProfile},
        dto::{
            build_media_attachments, build_media_streams_with_subtitles, BaseItemDto,
            CollectionFolderDto, ItemsResultDto, MediaSourceInfoDto, NameGuidPairDto,
            PlaybackInfoResponseDto, SeriesFolderDto, SubtitleStreamCtx, SynthItemDto,
            UserItemDataDto,
        },
        subtitles::discover_sidecars,
    },
    state::AppState,
};
use actix_web::{error, web, HttpResponse, Responder};
use pharos_core::{MediaItem, MediaKind, MediaStore, UserDataStore, UserId};
use pharos_jellyfin_api::kinds::{ItemType, SortField};
use pharos_store_sqlx::ServerConfigStore;
use serde::{Deserialize, Serialize};
use tracing::Instrument as _;

pub fn register(cfg: &mut web::ServiceConfig) {
    // T31: paths registered in lowercase only — the `LowercasePath`
    // middleware rewrites PascalCase requests before routing. Empty-
    // list stubs cover the long-tail endpoints jellyfin-web fetches
    // on the home + details pages so the client renders the empty
    // state instead of throwing a Response exception.
    cfg.route("/items", web::get().to(list_items))
        // /items/counts BEFORE /items/{id} so `Counts` doesn't match
        // as an item id.
        .route("/items/counts", web::get().to(items_counts))
        // LIB-B5 — /Items/Filters (legacy) + /Items/Filters2 power the
        // filter drawer; registered BEFORE /items/{id} so `Filters` /
        // `Filters2` don't match as an item id.
        .route("/items/filters", web::get().to(items_filters_legacy))
        .route("/items/filters2", web::get().to(items_filters2))
        // B67 — path-less Latest alias (Android/Google-TV), BEFORE /items/{id}
        // so `latest` doesn't parse as an item id (→ 400 "invalid id").
        .route("/items/latest", web::get().to(items_latest))
        .route("/items/{id}", web::get().to(get_item))
        .route("/users/{user_id}/items", web::get().to(list_user_items))
        .route(
            "/users/{user_id}/items/latest",
            web::get().to(list_user_items_latest),
        )
        .route(
            "/users/{user_id}/items/resume",
            web::get().to(list_user_items_resume),
        )
        // B65 — the path-less alias the Android/Google-TV app uses.
        .route("/useritems/resume", web::get().to(user_items_resume))
        .route(
            "/users/{user_id}/items/{item_id}",
            web::get().to(get_user_item),
        )
        .route("/users/{user_id}/views", web::get().to(user_views))
        .route("/userviews", web::get().to(user_views_query))
        .route(
            "/userviews/groupingoptions",
            web::get().to(view_grouping_options),
        )
        .route(
            "/users/{user_id}/groupingoptions",
            web::get().to(user_view_grouping_options),
        )
        .route("/library/virtualfolders", web::get().to(virtual_folders))
        .route(
            "/library/virtualfolders",
            web::post().to(add_virtual_folder),
        )
        .route(
            "/library/virtualfolders",
            web::delete().to(remove_virtual_folder),
        )
        // T69 — library-settings sub-endpoints (order after the base routes;
        // more-specific paths so no collision).
        .route(
            "/library/virtualfolders/libraryoptions",
            web::post().to(update_virtual_folder_options),
        )
        .route(
            "/library/virtualfolders/name",
            web::post().to(rename_virtual_folder),
        )
        .route(
            "/library/virtualfolders/paths",
            web::post().to(add_media_path),
        )
        .route(
            "/library/virtualfolders/paths",
            web::delete().to(remove_media_path),
        )
        .route(
            "/libraries/availableoptions",
            web::get().to(libraries_available_options),
        )
        .route(
            "/environment/directorycontents",
            web::get().to(environment_directory_contents),
        )
        .route("/library/mediafolders", web::get().to(media_folders))
        .route("/items/{id}/refresh", web::post().to(refresh_item))
        .route("/items/{id}/playbackinfo", web::get().to(playback_info))
        .route("/items/{id}/playbackinfo", web::post().to(playback_info));

    // NB: thememedia/themesongs/themevideos are deliberately NOT here — the
    // `stubs` module registers them with the correct jellyfin shapes
    // (`thememedia` → an AllThemeMediaResult with ThemeVideosResult/
    // ThemeSongsResult/SoundtrackSongsResult, each carrying an OwnerId).
    // Registering them here to `empty_items_result` (a bare {Items,…} list)
    // shadowed the stubs handler (actix matches the first-registered route),
    // so jellyfin-web's ThemeMediaPlayer hit `ThemeSongsResult.OwnerId` on
    // undefined and threw — an unhandled TypeError on the detail page that
    // broke the play flow.
    // FR-906 — a film's or show's extras. Jellyfin answers both with a bare
    // array of items, not a query result.
    cfg.route(
        "/items/{id}/specialfeatures",
        web::get().to(special_features),
    )
    .route(
        "/users/{user_id}/items/{id}/specialfeatures",
        web::get().to(user_special_features),
    )
    .route("/items/{id}/localtrailers", web::get().to(local_trailers))
    .route(
        "/users/{user_id}/items/{id}/localtrailers",
        web::get().to(user_local_trailers),
    );
    for path in ["/users/{user_id}/items/{item_id}/intros", "/shows/upcoming"] {
        cfg.route(path, web::get().to(empty_items_result));
    }
    cfg.route("/items/{id}/similar", web::get().to(items_similar));
    cfg.route("/items/{id}/ancestors", web::get().to(item_ancestors));
    // /Genres (LIB-C4) + /Studios (LIB-C3) are entity-backed: each lists
    // its entity rows with an item count via the indexed *_with_counts
    // store query (genres/item_genres, studios/item_studios).
    cfg.route("/genres", web::get().to(list_genres))
        .route("/musicgenres", web::get().to(list_music_genres))
        .route("/studios", web::get().to(list_studios))
        // /Artists + /Albums power jellyfin-web's music navigation.
        .route("/artists", web::get().to(list_artists))
        .route("/artists/albumartists", web::get().to(list_artists))
        .route("/albums", web::get().to(list_albums))
        // LIB-C2 — /Persons is now entity-backed (people + item_people).
        // /persons/{id} BEFORE the list so a person wire id doesn't fall
        // through to the list handler.
        .route("/persons/{id}", web::get().to(get_person))
        .route("/persons", web::get().to(list_persons))
        // LIB-C6 — /Tags is entity-backed (tags + item_tags). Lists every
        // tag with its count, name-ordered; /Items?ParentId=<tag id> +
        // ?Tags=a,b resolve through the item_tags indexed join.
        .route("/tags", web::get().to(list_tags));
    // LIB-C6 — manual tag mutation on an item. POST adds the `Tags`
    // (incremental, leaving existing tags intact); DELETE removes them.
    // Registered before /items/{id} would shadow them — they share the
    // /items/{id}/tags path which doesn't collide with the bare /items/{id}
    // GET (different method + extra segment), so order is not load-bearing
    // here, but kept explicit alongside the read routes.
    cfg.route("/items/{id}/tags", web::post().to(item_tags_add))
        .route("/items/{id}/tags", web::delete().to(item_tags_remove));
    // LIB-C5 — collections / box sets. The /{id}/items add+remove routes
    // are registered BEFORE the bare create + list so a collection wire id
    // segment doesn't shadow them. POST /collections creates (optionally
    // seeded); GET /collections lists every box set; the per-collection
    // members add/remove drive the manual CRUD Jellyfin clients use.
    cfg.route(
        "/collections/{id}/items",
        web::post().to(collection_items_add),
    )
    .route(
        "/collections/{id}/items",
        web::delete().to(collection_items_remove),
    )
    .route("/collections", web::post().to(create_collection))
    .route("/collections", web::get().to(list_collections))
    .route("/items/{id}/collections", web::get().to(item_collections));
    // /Shows/NextUp has a real impl now that episode hierarchy
    // exists. Keep it after the empty-stub loop so the route is
    // registered with our handler.
    cfg.route("/shows/nextup", web::get().to(shows_next_up));
    // Series-page hierarchy: jellyfin-web fetches a show's seasons and a
    // season's / series' episodes from these, not /Items?ParentId=.
    cfg.route("/shows/{id}/seasons", web::get().to(shows_seasons));
    cfg.route("/shows/{id}/episodes", web::get().to(shows_episodes));
}

async fn empty_items_result(_user: AuthUser) -> impl Responder {
    crate::api::jellyfin::wire::query_result(Vec::<serde_json::Value>::new(), 0, 0)
}

/// `GET /Items/Counts` — Jellyfin clients render a "library stats"
/// strip on the home page from this. Returns counts by kind +
/// aggregate name counts (Artist/Album/Genre) for the music view.
async fn items_counts(
    state: web::Data<AppState>,
    user: AuthUser,
) -> Result<impl Responder, actix_web::Error> {
    use std::collections::HashSet;
    let all = state
        .list_items_cached()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let all = crate::services::access::visible_items(&state, &user.0, all, "counts")
        .await
        .map_err(crate::api::jellyfin::access_error)?;
    let mut movies = 0u32;
    let mut episodes = 0u32;
    let mut audio = 0u32;
    let mut series: HashSet<&str> = HashSet::new();
    let mut artists: HashSet<&str> = HashSet::new();
    let mut albums: HashSet<&str> = HashSet::new();
    let mut genres: HashSet<&str> = HashSet::new();
    let mut books = 0u32;
    for i in all.iter() {
        match i.kind {
            MediaKind::Movie => movies += 1,
            MediaKind::Episode => {
                episodes += 1;
                if let Some(s) = i.series.as_ref() {
                    // LIB-C11 — count distinct shows by folder identity so
                    // same-name shows aren't undercounted.
                    series.insert(s.series_key());
                }
            }
            MediaKind::Audio => audio += 1,
            // 004-books — `ItemCountsDto.book_count` already existed and was
            // hardcoded to 0; now it counts.
            MediaKind::Book => books += 1,
        }
        if let Some(n) = i.probe.artist.as_deref() {
            artists.insert(n);
        }
        if let Some(n) = i.probe.album_artist.as_deref() {
            artists.insert(n);
        }
        if let Some(n) = i.probe.album.as_deref() {
            albums.insert(n);
        }
        if let Some(n) = i.probe.genre.as_deref() {
            genres.insert(n);
        }
    }
    Ok(crate::api::jellyfin::wire::json(&ItemCountsDto {
        movie_count: movies,
        series_count: series.len() as u32,
        episode_count: episodes,
        artist_count: artists.len() as u32,
        program_count: 0,
        trailer_count: 0,
        song_count: audio,
        album_count: albums.len() as u32,
        music_video_count: 0,
        box_set_count: 0,
        book_count: books,
        item_count: all.len() as u32,
        // GenreCount isn't in the SDK's ItemCounts model, but clients
        // sometimes read it and a strict client ignores unknown fields.
        genre_count: genres.len() as u32,
    }))
}

/// Jellyfin `ItemCounts` — the library "stats" strip. All twelve counts are
/// no-default (required) `Int` in the kotlin SDK; typed per B78/V38 so none
/// can be dropped. `GenreCount` is a tolerated pharos extension.
#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct ItemCountsDto {
    movie_count: u32,
    series_count: u32,
    episode_count: u32,
    artist_count: u32,
    program_count: u32,
    trailer_count: u32,
    song_count: u32,
    album_count: u32,
    music_video_count: u32,
    box_set_count: u32,
    book_count: u32,
    item_count: u32,
    genre_count: u32,
}

/// LIB-B5 — the `?ParentId=` / `?IncludeItemTypes=` / user-data scope a
/// filter-drawer request carries. A subset of `ListQuery`; reused to build
/// the base [`pharos_core::MediaQuery`] the facet counts aggregate over.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
struct FiltersQuery {
    #[serde(default)]
    parent_id: Option<String>,
    #[serde(default)]
    include_item_types: Option<String>,
    #[serde(default)]
    is_favorite: Option<bool>,
    #[serde(default)]
    is_played: Option<bool>,
    #[serde(default)]
    #[allow(dead_code)]
    user_id: Option<String>,
}

/// `QueryFiltersLegacy` — flat facet-value arrays (no counts, no ids). Every
/// field defaults to `[]` in the SDK, so nothing is crash-required, but typed
/// per B78/V38 for a compile-checked shape.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "PascalCase")]
struct QueryFiltersLegacyDto<'a> {
    genres: Vec<&'a str>,
    tags: Vec<&'a str>,
    official_ratings: Vec<&'a str>,
    years: Vec<i64>,
}

/// A `NameGuidPair` facet element (`Genres` / `Studios` in `QueryFilters`).
#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct NameGuidFacetDto<'a> {
    name: &'a str,
    id: &'a str,
}

/// A `NameValuePair` facet element (`AudioLanguages` / `SubtitleLanguages` in
/// `QueryFilters`): `Name` is the display name, `Value` the code a
/// `?AudioLanguages=` chip sends back.
#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct NameValueFacetDto {
    name: String,
    value: String,
}

fn language_facet_pairs(fs: &[pharos_core::FacetValue]) -> Vec<NameValueFacetDto> {
    fs.iter()
        .map(|f| NameValueFacetDto {
            name: pharos_jellyfin_api::dto::language_display_name(&f.value),
            value: f.value.clone(),
        })
        .collect()
}

/// A facet value carrying its item count — the element type of the pharos
/// `FacetCounts` extension (not part of the SDK `QueryFilters`; strict clients
/// ignore the whole unknown block).
#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct CountedFacetDto<'a> {
    name: &'a str,
    id: &'a str,
    count: u32,
}

/// The pharos `FacetCounts` extension object rolled into the `QueryFilters`
/// (`Filters2`) response so a filter UI can render "Action (42)".
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "PascalCase")]
struct FacetCountsDto<'a> {
    genres: Vec<CountedFacetDto<'a>>,
    studios: Vec<CountedFacetDto<'a>>,
    tags: Vec<CountedFacetDto<'a>>,
    years: Vec<CountedFacetDto<'a>>,
    official_ratings: Vec<CountedFacetDto<'a>>,
}

/// `QueryFilters` (`Filters2`) — `Genres`/`Studios` as `NameGuidPair[]`, the
/// rest as flat arrays, plus the pharos `FacetCounts` extension. All SDK
/// fields default to `[]`; typed per B78/V38.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "PascalCase")]
struct QueryFiltersDto<'a> {
    genres: Vec<NameGuidFacetDto<'a>>,
    studios: Vec<NameGuidFacetDto<'a>>,
    tags: Vec<&'a str>,
    official_ratings: Vec<&'a str>,
    years: Vec<i64>,
    audio_languages: Vec<NameValueFacetDto>,
    subtitle_languages: Vec<NameValueFacetDto>,
    facet_counts: FacetCountsDto<'a>,
}

/// Build the base [`pharos_core::MediaQuery`] (parent + kind + user-data
/// scope, NO sort/paging) the facet counts aggregate over, narrowed to what
/// the user's policy lets them see (B1593): a facet value or count of an item
/// the user may not open names that item.
async fn build_facet_base(
    state: &AppState,
    user: &pharos_core::User,
    q: &FiltersQuery,
) -> Result<Option<pharos_core::MediaQuery>, actix_web::Error> {
    let user_id = user.id;
    use pharos_core::{MediaQuery, UserDataQuery};
    let parent = resolve_parent_filter(state, q.parent_id.as_deref())
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    if matches!(parent, ParentResolution::Empty) {
        return Ok(None);
    }
    let mut mq = MediaQuery::default();
    match &parent {
        ParentResolution::Filter(pf) => mq.parent = Some(pf.clone()),
        ParentResolution::PathPrefix(p) => mq.filters.path_prefix = Some(p.clone()),
        ParentResolution::GenreProbe(t) => mq.filters.genre_probe_token = Some(t.clone()),
        ParentResolution::All | ParentResolution::Empty => {}
    }
    let kinds = parse_kind_filter(q.include_item_types.as_deref());
    match crate::services::library::books_default(state, &parent, &kinds) {
        KindFilter::Unset => {}
        KindFilter::Kinds(wanted) => mq.kinds = wanted,
        // "You asked for nothing" — the same shape an empty-but-present `Ids=`
        // uses, so the query matches nothing instead of everything.
        KindFilter::MatchesNothing => {
            mq.filters.ids_present = true;
            mq.filters.ids.clear();
        }
    }
    if q.is_favorite.is_some() || q.is_played.is_some() {
        mq.user_data = UserDataQuery {
            user: Some(user_id),
            is_favorite: q.is_favorite,
            is_played: q.is_played,
            is_resumable: false,
        };
    }
    apply_policy_scope(&mut mq, &user.policy, &state.parental_ratings);
    Ok(Some(mq))
}

/// `GET /Items/Filters` (legacy `QueryFiltersLegacy` shape) — flat string /
/// int arrays of the distinct facet values in scope. No counts in the wire
/// shape (the legacy endpoint never carried them), but the values are
/// derived from the SAME `facets()` aggregate as `/Items/Filters2`.
async fn items_filters_legacy(
    state: web::Data<AppState>,
    user: AuthUser,
    q: CiQuery<FiltersQuery>,
) -> Result<impl Responder, actix_web::Error> {
    use pharos_core::FacetRequest;
    let Some(base) = build_facet_base(&state, &user.0, &q).await? else {
        return Ok(crate::api::jellyfin::wire::json(
            &QueryFiltersLegacyDto::default(),
        ));
    };
    let req = FacetRequest::default();
    let facets = state
        .stores
        .facets(&base, &req)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let genres: Vec<&str> = facets.genres.iter().map(|f| f.value.as_str()).collect();
    let tags: Vec<&str> = facets.tags.iter().map(|f| f.value.as_str()).collect();
    let ratings: Vec<&str> = facets
        .official_ratings
        .iter()
        .map(|f| f.value.as_str())
        .collect();
    let years: Vec<i64> = facets
        .years
        .iter()
        .filter_map(|f| f.value.parse::<i64>().ok())
        .collect();
    Ok(crate::api::jellyfin::wire::json(&QueryFiltersLegacyDto {
        genres,
        tags,
        official_ratings: ratings,
        years,
    }))
}

/// `GET /Items/Filters2` (`QueryFiltersDto` shape) — `Genres` + `Studios`
/// as `NameGuidPair[]` (Name + Id wire id), `Tags` as strings, plus the
/// LIB-B5 per-facet COUNTS (the data a filter UI needs to render
/// "Action (42)"). The counts ride in a `FacetCounts` extension object —
/// Jellyfin clients ignore unknown fields, so the response stays
/// Filters2-compatible while exposing the counts pharos computes.
async fn items_filters2(
    state: web::Data<AppState>,
    user: AuthUser,
    q: CiQuery<FiltersQuery>,
) -> Result<impl Responder, actix_web::Error> {
    use pharos_core::FacetRequest;
    let Some(base) = build_facet_base(&state, &user.0, &q).await? else {
        return Ok(crate::api::jellyfin::wire::json(&QueryFiltersDto::default()));
    };
    let req = FacetRequest {
        audio_languages: true,
        subtitle_languages: true,
        ..FacetRequest::default()
    };
    let facets = state
        .stores
        .facets(&base, &req)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let tags: Vec<&str> = facets.tags.iter().map(|f| f.value.as_str()).collect();
    let ratings: Vec<&str> = facets
        .official_ratings
        .iter()
        .map(|f| f.value.as_str())
        .collect();
    let years: Vec<i64> = facets
        .years
        .iter()
        .filter_map(|f| f.value.parse::<i64>().ok())
        .collect();
    Ok(crate::api::jellyfin::wire::json(&QueryFiltersDto {
        audio_languages: language_facet_pairs(&facets.audio_languages),
        subtitle_languages: language_facet_pairs(&facets.subtitle_languages),
        genres: name_guid_facets(&facets.genres),
        studios: name_guid_facets(&facets.studios),
        tags,
        official_ratings: ratings,
        years,
        facet_counts: FacetCountsDto {
            genres: counted_facets(&facets.genres),
            studios: counted_facets(&facets.studios),
            tags: counted_facets(&facets.tags),
            years: counted_facets(&facets.years),
            official_ratings: counted_facets(&facets.official_ratings),
        },
    }))
}

/// `NameGuidPair[]` for the entity facets (`Genres` / `Studios`).
fn name_guid_facets(fs: &[pharos_core::FacetValue]) -> Vec<NameGuidFacetDto<'_>> {
    fs.iter()
        .map(|f| NameGuidFacetDto {
            name: &f.value,
            id: &f.wire_id,
        })
        .collect()
}

/// `(value, id, count)` buckets for the pharos `FacetCounts` extension.
fn counted_facets(fs: &[pharos_core::FacetValue]) -> Vec<CountedFacetDto<'_>> {
    fs.iter()
        .map(|f| CountedFacetDto {
            name: &f.value,
            id: &f.wire_id,
            count: f.count,
        })
        .collect()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
struct SimilarQuery {
    #[serde(default = "default_similar_limit")]
    limit: u32,
    #[serde(default)]
    #[allow(dead_code)]
    user_id: Option<String>,
    /// jellyfin-web's album detail passes the album artist here so "More
    /// Like This" surfaces OTHER artists' albums, not the same discography
    /// the "More From" rail already shows.
    #[serde(default)]
    exclude_artist_ids: Option<String>,
}
fn default_similar_limit() -> u32 {
    12
}

/// `GET /Items/{id}/Similar` — "more like this" for the item-detail
/// view. Heuristic, ordered by overlap score. An item must share a REAL
/// signal (same series / album / album_artist / genre / parent folder) to
/// appear — same media-kind alone is only a tiebreak, never a qualifier, so
/// a thin-metadata library returns a short/empty rail rather than an
/// alphabetical dump of unrelated content (B83).
///
/// - Episode → other episodes in the same Series (excluding self).
/// - Audio → tracks sharing album → album_artist → genre.
/// - Movie → other Movies sharing a genre or the same folder/category.
async fn items_similar(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
    q: CiQuery<SimilarQuery>,
) -> Result<impl Responder, actix_web::Error> {
    let id_str = path.into_inner();
    let id: u64 = match pharos_jellyfin_api::dto::parse_item_id(&id_str).ok_or(()) {
        Ok(v) => v,
        // Synth ids: MusicAlbum / MusicArtist get real music-to-music
        // similarity (they're the ids jellyfin-web's album + artist detail
        // pages put in "More Like This"); other synth families (library /
        // series / season / genre) keep the empty result.
        Err(_) => {
            return music_similar(&state, &user.0, &id_str, &q).await;
        }
    };
    crate::api::jellyfin::require_item_access(&state, &user.0, id, "item").await?;
    let all = state
        .list_items_cached()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let Some(target) = all.iter().find(|i| i.id == id) else {
        return Ok(crate::api::jellyfin::wire::query_result(
            Vec::<serde_json::Value>::new(),
            0,
            0,
        ));
    };
    // Score every other item by overlap with the target.
    let mut scored: Vec<(u32, &MediaItem)> = all
        .iter()
        .filter(|i| i.id != target.id)
        .map(|i| (similarity_score(target, i), i))
        .filter(|(s, _)| *s > 0)
        .collect();
    crate::services::access::retain_visible(&state, &user.0, &mut scored, |s| s.1.id, "similar")
        .await
        .map_err(crate::api::jellyfin::access_error)?;
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.title.cmp(&b.1.title)));
    let picks: Vec<&MediaItem> = scored
        .iter()
        .map(|(_, i)| *i)
        .take(q.limit as usize)
        .collect();
    let ids: Vec<u64> = picks.iter().map(|i| i.id).collect();
    let user_data = state
        .stores
        .user_data_bulk(user.0.id, &ids)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let mut dtos: Vec<BaseItemDto> = picks
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let ud = user_data.get(i).copied().unwrap_or_default();
            BaseItemDto::from_domain_with_user_data(item, &state.server_id, ud)
                .with_converted_book(
                    crate::book_convert::converted_book_path(state.books.as_ref(), item).as_deref(),
                )
                .with_trickplay(
                    &item.probe,
                    &state.generated_trickplay_widths(item.id),
                    state.trickplay_interval_ms,
                )
        })
        .collect();
    fill_parent_ids(&state, &mut dtos, &picks);
    let total = dtos.len() as u32;
    Ok(crate::api::jellyfin::wire::query_result(dtos, total, 0))
}

/// FR-906 — `GET /Items/{id}/SpecialFeatures`: every extra of the film or
/// show `id` names that the caller may see, trailers first.
async fn special_features(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> Result<HttpResponse, actix_web::Error> {
    extras_response(&state, &user.0, &path.into_inner(), false).await
}

async fn user_special_features(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<(String, String)>,
) -> Result<HttpResponse, actix_web::Error> {
    extras_response(&state, &user.0, &path.into_inner().1, false).await
}

/// FR-906 — `GET /Items/{id}/LocalTrailers`: the trailers among them.
async fn local_trailers(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> Result<HttpResponse, actix_web::Error> {
    extras_response(&state, &user.0, &path.into_inner(), true).await
}

async fn user_local_trailers(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<(String, String)>,
) -> Result<HttpResponse, actix_web::Error> {
    extras_response(&state, &user.0, &path.into_inner().1, true).await
}

async fn extras_response(
    state: &AppState,
    user: &pharos_core::User,
    id_str: &str,
    trailers_only: bool,
) -> Result<HttpResponse, actix_web::Error> {
    // The owner first: its extras are shown exactly when it is (V1608).
    if let Some(id) = pharos_jellyfin_api::dto::parse_item_id(id_str) {
        crate::api::jellyfin::require_item_access(state, user, id, "extras").await?;
    } else if !crate::services::library::parent_has_visible_items(state, user, id_str)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?
    {
        return Err(error::ErrorNotFound("not found"));
    }
    let mut extras = crate::services::extras::extras_of(state, user, id_str)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    if trailers_only {
        extras.retain(|e| {
            e.extra
                .as_ref()
                .is_some_and(|x| x.kind == pharos_core::ExtraKind::Trailer)
        });
    }
    let ids: Vec<u64> = extras.iter().map(|i| i.id).collect();
    let user_data = state
        .stores
        .user_data_bulk(user.id, &ids)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let dtos: Vec<BaseItemDto> = extras
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let ud = user_data.get(i).copied().unwrap_or_default();
            BaseItemDto::from_domain_with_user_data(item, &state.server_id, ud).with_trickplay(
                &item.probe,
                &state.generated_trickplay_widths(item.id),
                state.trickplay_interval_ms,
            )
        })
        .collect();
    Ok(HttpResponse::Ok().json(dtos))
}

/// "More Like This" for the synth MusicAlbum / MusicArtist detail pages.
/// Album target → other albums scored by shared album artist + genre-token
/// overlap (minus `ExcludeArtistIds` discographies — the "More From" rail
/// already shows those). Artist target → other artists by genre-token
/// overlap across their tracks. Unknown synth families → empty.
async fn music_similar(
    state: &AppState,
    user: &pharos_core::User,
    id_str: &str,
    q: &SimilarQuery,
) -> Result<HttpResponse, actix_web::Error> {
    use crate::api::jellyfin::dto::{album_id_for, artist_id_for};
    let empty = || crate::api::jellyfin::wire::query_result(Vec::<serde_json::Value>::new(), 0, 0);
    let mut all = state
        .list_items_cached()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    // Both the target and its neighbours come from tracks `user` may reach
    // (V187).
    if !user.policy.enable_all_folders {
        let mut visible: Vec<MediaItem> = all.as_ref().clone();
        crate::services::access::retain_visible(state, user, &mut visible, |t| t.id, "similar")
            .await
            .map_err(crate::api::jellyfin::access_error)?;
        all = std::sync::Arc::new(visible);
    }
    // B92 — canonicalise the dashed synth album/artist id the kotlin SDK sends
    // so it matches the dashless `album_id_for`/`artist_id_for` hash below.
    let wanted = canonical_wire_id(id_str).to_ascii_lowercase();

    // Genre tokens of a track ("Rock, Nu Metal" → {rock, nu metal}).
    fn genre_tokens(i: &MediaItem, out: &mut std::collections::HashSet<String>) {
        if let Some(g) = i.probe.genre.as_deref() {
            for t in g.split([',', ';', '/', '|']) {
                let t = t.trim().to_lowercase();
                if !t.is_empty() {
                    out.insert(t);
                }
            }
        }
    }

    // Album target?
    let target_album = all.iter().find(|i| {
        i.kind == pharos_core::MediaKind::Audio
            && i.probe
                .album
                .as_deref()
                .is_some_and(|a| album_id_for(a).eq_ignore_ascii_case(&wanted))
    });
    if let Some(sample) = target_album {
        let album_name = sample.probe.album.clone().unwrap_or_default();
        let target_artist = sample
            .probe
            .album_artist
            .clone()
            .or_else(|| sample.probe.artist.clone());
        let mut target_genres = std::collections::HashSet::new();
        for t in all.iter().filter(|i| {
            i.probe
                .album
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(&album_name))
        }) {
            genre_tokens(t, &mut target_genres);
        }
        let excluded = id_set(q.exclude_artist_ids.as_deref());
        // Keep every track; the exclusions below are ALBUM-level.
        let mut aggs = aggregate_albums(all.iter(), |_| true, |i| state.is_audiobook(i));
        aggs.retain(|a| !a.name.eq_ignore_ascii_case(&album_name));
        if !excluded.is_empty() {
            aggs.retain(|a| {
                !a.album_artist
                    .as_deref()
                    .is_some_and(|ar| excluded.contains(&artist_id_for(ar).to_ascii_lowercase()))
            });
        }
        // Score: same album artist strongest, then genre-token overlap.
        let mut scored: Vec<(u32, &AlbumAgg)> = aggs
            .iter()
            .map(|a| {
                let mut score = 0u32;
                if let (Some(t), Some(c)) = (target_artist.as_deref(), a.album_artist.as_deref()) {
                    if t.eq_ignore_ascii_case(c) {
                        score += 50;
                    }
                }
                let mut g = std::collections::HashSet::new();
                for t in all.iter().filter(|i| {
                    i.probe
                        .album
                        .as_deref()
                        .is_some_and(|al| al.eq_ignore_ascii_case(&a.name))
                }) {
                    genre_tokens(t, &mut g);
                }
                score += 20 * g.intersection(&target_genres).count() as u32;
                (score, a)
            })
            .filter(|(s, _)| *s > 0)
            .collect();
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.name.to_lowercase().cmp(&b.1.name.to_lowercase()))
        });
        let mut items: Vec<serde_json::Value> = Vec::new();
        for (_, a) in scored.iter().take(q.limit as usize) {
            items.push(synth_album_dto(state, a).await);
        }
        let total = items.len() as u32;
        return Ok(crate::api::jellyfin::wire::query_result(items, total, 0));
    }

    // Artist target?
    let mut artist_name: Option<String> = None;
    for i in all.iter() {
        for cand in [i.probe.album_artist.as_deref(), i.probe.artist.as_deref()] {
            if let Some(n) = cand.filter(|n| !n.is_empty()) {
                if artist_id_for(n).eq_ignore_ascii_case(&wanted) {
                    artist_name = Some(n.to_string());
                    break;
                }
            }
        }
        if artist_name.is_some() {
            break;
        }
    }
    let Some(artist) = artist_name else {
        return Ok(empty());
    };
    let of_artist = |i: &MediaItem, name: &str| {
        [i.probe.album_artist.as_deref(), i.probe.artist.as_deref()]
            .into_iter()
            .flatten()
            .any(|a| a.eq_ignore_ascii_case(name))
    };
    let mut target_genres = std::collections::HashSet::new();
    for t in all.iter().filter(|i| of_artist(i, &artist)) {
        genre_tokens(t, &mut target_genres);
    }
    // Candidate artists: every other distinct artist name.
    let mut seen = std::collections::HashSet::new();
    let mut scored: Vec<(u32, String)> = Vec::new();
    for i in all.iter() {
        for cand in [i.probe.album_artist.as_deref(), i.probe.artist.as_deref()] {
            let Some(n) = cand.filter(|n| !n.is_empty()) else {
                continue;
            };
            if n.eq_ignore_ascii_case(&artist) || !seen.insert(n.to_lowercase()) {
                continue;
            }
            let mut g = std::collections::HashSet::new();
            for t in all.iter().filter(|x| of_artist(x, n)) {
                genre_tokens(t, &mut g);
            }
            let score = 20 * g.intersection(&target_genres).count() as u32;
            if score > 0 {
                scored.push((score, n.to_string()));
            }
        }
    }
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase()))
    });
    let items: Vec<SynthItemDto> = scored
        .iter()
        .take(q.limit as usize)
        .map(|(_, n)| SynthItemDto {
            image_tags: Some(Default::default()),
            backdrop_image_tags: Some(Vec::new()),
            genres: Some(Vec::new()),
            tags: Some(Vec::new()),
            ..SynthItemDto::folder(
                artist_id_for(n),
                n.clone(),
                state.server_id.clone(),
                ItemType::MusicArtist.as_wire(),
            )
        })
        .collect();
    let total = items.len() as u32;
    Ok(crate::api::jellyfin::wire::query_result(items, total, 0))
}

/// Score `candidate` for similarity to `target`. Higher = more
/// similar. Zero excludes.
fn similarity_score(target: &MediaItem, candidate: &MediaItem) -> u32 {
    // Hard media-class gate: music is only ever similar to music, video to
    // video. Without it a shared genre string ("Rock" on a concert film,
    // "Anime" on a soundtrack) surfaced TV shows/movies under an audio
    // track's "More Like This".
    let is_audio = |k: pharos_core::MediaKind| matches!(k, pharos_core::MediaKind::Audio);
    if is_audio(target.kind) != is_audio(candidate.kind) {
        return 0;
    }
    let mut s = 0u32;
    // Same Series (Episode) is the strongest signal. LIB-C11 — compare
    // on the folder-keyed identity so two same-name shows in distinct
    // folders aren't treated as one. Falls back to name for legacy rows.
    if let (Some(t), Some(c)) = (target.series.as_ref(), candidate.series.as_ref()) {
        if t.series_key().eq_ignore_ascii_case(c.series_key()) {
            s += 100;
        }
    }
    // Same album_artist (Audio) — same artist's catalogue.
    if let (Some(t), Some(c)) = (
        target.probe.album_artist.as_deref(),
        candidate.probe.album_artist.as_deref(),
    ) {
        if t.eq_ignore_ascii_case(c) {
            s += 50;
        }
    }
    // Same album (Audio) — same album's tracks.
    if let (Some(t), Some(c)) = (
        target.probe.album.as_deref(),
        candidate.probe.album.as_deref(),
    ) {
        if t.eq_ignore_ascii_case(c) {
            s += 40;
        }
    }
    // Same genre — broadly works for every kind.
    if let (Some(t), Some(c)) = (
        target.probe.genre.as_deref(),
        candidate.probe.genre.as_deref(),
    ) {
        if t.eq_ignore_ascii_case(c) {
            s += 20;
        }
    }
    // Same immediate parent directory — in a mixed single-root library the
    // user's folder layout is the most reliable "same content group" signal
    // pharos has (movie files rarely carry embedded genre metadata). Two
    // items sharing a folder (a film's parts/extras, or a flat category
    // directory like `…/Movies/*`) are genuinely related; an unrelated
    // `…/Training/*` clip is not. B83 — this keeps "More Like This" inside
    // the target's category instead of leaking across it.
    if let (Some(t), Some(c)) = (target.path.parent(), candidate.path.parent()) {
        if !t.as_os_str().is_empty() && t == c {
            s += 15;
        }
    }
    // Same kind is a TIEBREAK, never a qualifier. A bare same-kind match
    // (Movie vs Movie with no shared series/genre/folder) previously scored
    // 5 and passed the `>0` gate in `items_similar`, turning "More Like This"
    // into an alphabetical dump of every same-kind item in the library — a
    // Movies film surfaced unrelated AWS training videos (B83). Only nudge
    // items that ALREADY share a real signal so ties sort kind-first; an item
    // with no real overlap stays at 0 and is filtered out.
    if s > 0 && target.kind == candidate.kind {
        s = s.saturating_add(5);
    }
    s
}

/// `GET /Genres` — aggregate every distinct `genre` tag across all
/// items into a flat list. Each entry carries a stable id derived
/// via dto::genre_id_for, so /Items?ParentId={id} pivots cleanly
/// once that branch is wired (currently library/series/season only).
///
/// `IncludeItemTypes` narrows it, as in Jellyfin, to the genres items of
/// those kinds carry, each counted over those items only: the Kobo app asks
/// `IncludeItemTypes=Book` for a book's subjects without every film genre
/// beside them (V1450). A list naming no stored kind leaves it unnarrowed.
async fn list_genres(
    state: web::Data<AppState>,
    user: AuthUser,
    q: CiQuery<GenresQuery>,
) -> Result<impl Responder, actix_web::Error> {
    use pharos_core::GenreStore;
    // LIB-C4 — genres are now entity rows. Lazily backfill the join from
    // the legacy probe.genre strings on first read after upgrade so rows
    // scanned before C4 still surface (idempotent; later scans keep the
    // join current). Then list the rows with their item counts; the `Id`
    // stays the 32-hex genre_id_for(name) wire id (= genres.wire_id) so
    // existing client URLs + the /Items?ParentId pivot keep resolving.
    state
        .stores
        .backfill_genres()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let rows = state
        .stores
        .genres_with_counts()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let rows = visible_entity_rows(
        &state,
        &user.0,
        EntityKind::Genre,
        rows,
        |gc| (&gc.genre.wire_id, gc.item_count),
        |w| {
            let state = state.clone();
            async move { state.stores.item_ids_for_genre(&w).await }
        },
    )
    .await
    .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let kinds = ItemType::stored_kinds(q.0.include_item_types.as_deref().unwrap_or_default());
    let rows = if kinds.is_empty() {
        rows
    } else {
        genres_of_kinds(&state, &user, rows, &kinds).await?
    };
    let items: Vec<SynthItemDto> = rows
        .iter()
        .map(|(gc, count)| SynthItemDto {
            child_count: Some(*count),
            ..SynthItemDto::folder(
                gc.genre.wire_id.clone(),
                gc.genre.name.clone(),
                state.server_id.clone(),
                "Genre",
            )
        })
        .collect();
    let total = items.len() as u32;
    Ok(crate::api::jellyfin::wire::query_result(items, total, 0))
}

/// `/Genres` query: only the kind narrowing is read.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct GenresQuery {
    include_item_types: Option<String>,
}

/// `rows` narrowed to the genres an item of `kinds` the user can see
/// carries, each counted over those items.
async fn genres_of_kinds(
    state: &web::Data<AppState>,
    user: &AuthUser,
    rows: Vec<(pharos_core::GenreCount, u32)>,
    kinds: &[MediaKind],
) -> Result<Vec<(pharos_core::GenreCount, u32)>, actix_web::Error> {
    use pharos_core::GenreStore;
    use std::collections::HashSet;
    let all = state
        .list_items_cached()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let all = crate::services::access::visible_items(state, &user.0, all, "genres")
        .await
        .map_err(crate::api::jellyfin::access_error)?;
    let wanted: HashSet<pharos_core::MediaId> = all
        .iter()
        .filter(|item| kinds.contains(&item.kind))
        .map(|item| item.id)
        .collect();
    let mut kept = Vec::new();
    for (gc, _) in rows {
        let ids = state
            .stores
            .item_ids_for_genre(&gc.genre.wire_id)
            .await
            .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
        let count = ids.iter().filter(|id| wanted.contains(id)).count();
        if count > 0 {
            kept.push((gc, u32::try_from(count).unwrap_or(u32::MAX)));
        }
    }
    Ok(kept)
}

/// `GET /MusicGenres` — the genres carried by AUDIO items only, typed
/// `MusicGenre`.
///
/// jellyfin-web's music library reaches for this endpoint by name
/// (`ApiClient.getMusicGenres` → `GET /MusicGenres`), and its call has no
/// `.catch`: with the route absent the 404 rejected a promise nothing was
/// waiting on and the Genres tab spun forever. Serving `/Genres` here instead
/// would list every film and television genre alongside the music ones, which
/// is not what the tab means.
///
/// Ids come from [`genres_with_counts`] rather than being re-derived, so a
/// music genre's `Id` is byte-identical to the one `/Genres` hands out and the
/// `/Items?ParentId=<genre id>` pivot resolves unchanged. Only the membership
/// and the counts are recomputed over audio.
///
/// [`genres_with_counts`]: pharos_core::GenreStore::genres_with_counts
async fn list_music_genres(
    state: web::Data<AppState>,
    user: AuthUser,
) -> Result<impl Responder, actix_web::Error> {
    use pharos_core::GenreStore;
    use std::collections::HashMap;
    state
        .stores
        .backfill_genres()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let rows = state
        .stores
        .genres_with_counts()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let all = state
        .list_items_cached()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let all = crate::services::access::visible_items(&state, &user.0, all, "genres")
        .await
        .map_err(crate::api::jellyfin::access_error)?;

    // Count each genre over audio items only. `probe.genre` is the raw tag
    // string and may pack several genres, so it is split on the same
    // `|`/`,` convention the entity backfill uses — otherwise "Rock, Indie"
    // would be its own single genre and match nothing.
    let mut audio_counts: HashMap<String, u32> = HashMap::new();
    for item in all.iter().filter(|i| i.kind == MediaKind::Audio) {
        let Some(raw) = item.probe.genre.as_deref() else {
            continue;
        };
        for name in pharos_core::split_genre_field(raw) {
            *audio_counts.entry(name.to_lowercase()).or_default() += 1;
        }
    }

    let items: Vec<SynthItemDto> = rows
        .iter()
        .filter_map(|gc| {
            let count = *audio_counts.get(&gc.genre.name.to_lowercase())?;
            Some(SynthItemDto {
                child_count: Some(count),
                ..SynthItemDto::folder(
                    gc.genre.wire_id.clone(),
                    gc.genre.name.clone(),
                    state.server_id.clone(),
                    "MusicGenre",
                )
            })
        })
        .collect();
    let total = items.len() as u32;
    Ok(crate::api::jellyfin::wire::query_result(items, total, 0))
}

/// `GET /Artists` — aggregate artist + album_artist tags. Each
/// entry's `Id` is stable per name; clicking through goes to
/// /Items?ParentId={id} which restrict_to_parent resolves.
async fn list_artists(
    state: web::Data<AppState>,
    user: AuthUser,
    q: CiQuery<ListQuery>,
) -> Result<impl Responder, actix_web::Error> {
    use std::collections::HashSet;
    let all = state
        .list_items_cached()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let all = crate::services::access::visible_items(&state, &user.0, all, "artists")
        .await
        .map_err(crate::api::jellyfin::access_error)?;
    // A-Z letter picker filters by artist name.
    let name_prefix = q
        .name_starts_with
        .as_deref()
        .or(q.name_starts_with_or_greater.as_deref())
        .map(|s| s.to_lowercase())
        .filter(|s| !s.is_empty());
    let mut seen: HashSet<String> = HashSet::new();
    let mut names: Vec<String> = Vec::new();
    for i in all.iter() {
        for src in [i.probe.album_artist.as_deref(), i.probe.artist.as_deref()] {
            if let Some(n) = src.filter(|s| !s.is_empty()) {
                if name_prefix
                    .as_deref()
                    .is_none_or(|pre| name_matches_letter(n, pre))
                    && seen.insert(n.to_string())
                {
                    names.push(n.to_string());
                }
            }
        }
    }
    names.sort();
    let items: Vec<SynthItemDto> = names.iter().map(|n| artist_folder(&state, n)).collect();
    let mut items = items;
    crate::api::jellyfin::images::stamp_synth_image_tags(&state, &mut items).await;
    let total = items.len() as u32;
    Ok(crate::api::jellyfin::wire::query_result(items, total, 0))
}

/// `GET /Albums` — aggregate distinct album names. Each entry
/// carries the album_artist so jellyfin-web's track tile renders the
/// "Album • Artist" subtitle without a follow-up fetch.
async fn list_albums(
    state: web::Data<AppState>,
    user: AuthUser,
    q: CiQuery<ListQuery>,
) -> Result<impl Responder, actix_web::Error> {
    use crate::api::jellyfin::dto::{album_id_for, artist_id_for};
    use std::collections::HashMap;
    let all = state
        .list_items_cached()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let all = crate::services::access::visible_items(&state, &user.0, all, "albums")
        .await
        .map_err(crate::api::jellyfin::access_error)?;
    // A-Z letter picker filters by album name.
    let name_prefix = q
        .name_starts_with
        .as_deref()
        .or(q.name_starts_with_or_greater.as_deref())
        .map(|s| s.to_lowercase())
        .filter(|s| !s.is_empty());
    // Map album_name → (album_artist, sample track id) so a click
    // into the album renders with the right artist on the tile.
    let mut albums: HashMap<String, Option<String>> = HashMap::new();
    for i in all.iter() {
        let Some(name) = i.probe.album.as_deref() else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        if name_prefix
            .as_deref()
            .is_some_and(|pre| !name_matches_letter(name, pre))
        {
            continue;
        }
        let entry = albums.entry(name.to_string()).or_insert(None);
        if entry.is_none() {
            *entry = i
                .probe
                .album_artist
                .clone()
                .or_else(|| i.probe.artist.clone());
        }
    }
    let mut names: Vec<&String> = albums.keys().collect();
    names.sort();
    let items: Vec<SynthItemDto> = names
        .into_iter()
        .map(|n| {
            let artist = albums.get(n).and_then(|a| a.clone());
            SynthItemDto {
                image_tags: Some(Default::default()),
                backdrop_image_tags: Some(Vec::new()),
                genres: Some(Vec::new()),
                tags: Some(Vec::new()),
                album_artist: artist.clone(),
                // `Artists` (strings) as well as `AlbumArtists` (NameGuidPair):
                // see SynthItemDto::artists for why the client needs both.
                artists: artist.as_ref().map(|a| vec![a.clone()]),
                album_artists: artist.as_ref().map(|a| {
                    vec![NameGuidPairDto {
                        name: a.clone(),
                        id: artist_id_for(a),
                    }]
                }),
                ..SynthItemDto::folder(
                    album_id_for(n),
                    n.clone(),
                    state.server_id.clone(),
                    ItemType::MusicAlbum.as_wire(),
                )
            }
        })
        .collect();
    let mut items = items;
    crate::api::jellyfin::images::stamp_synth_image_tags(&state, &mut items).await;
    let total = items.len() as u32;
    Ok(crate::api::jellyfin::wire::query_result(items, total, 0))
}

/// `GET /Studios` — LIB-C3: studios (production companies / TV networks)
/// as entity rows. Lists every studio with its item count, name-ordered,
/// `Id` = the 32-hex studio wire id (= `studios.wire_id` =
/// `studio_id_for(name)`), so a client click routes to
/// `/Items?ParentId=<studio id>` which `restrict_to_parent` resolves via
/// the `item_studios` indexed join. Replaces the old stub that aggregated
/// `album_artist` (a music-path stand-in that never reflected real
/// production studios). Unlike /Genres there is no backfill (no legacy
/// studio column on media_items); studios come purely from the scanner
/// wire-in of MetadataResult.studios.
async fn list_studios(
    state: web::Data<AppState>,
    user: AuthUser,
) -> Result<impl Responder, actix_web::Error> {
    use pharos_core::StudioStore;
    let rows = state
        .stores
        .studios_with_counts()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let rows = visible_entity_rows(
        &state,
        &user.0,
        EntityKind::Studio,
        rows,
        |sc| (&sc.studio.wire_id, sc.item_count),
        |w| {
            let state = state.clone();
            async move { state.stores.item_ids_for_studio(&w).await }
        },
    )
    .await
    .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let items: Vec<SynthItemDto> = rows
        .iter()
        .map(|(sc, count)| SynthItemDto {
            child_count: Some(*count),
            ..SynthItemDto::folder(
                sc.studio.wire_id.clone(),
                sc.studio.name.clone(),
                state.server_id.clone(),
                "Studio",
            )
        })
        .collect();
    let total = items.len() as u32;
    Ok(crate::api::jellyfin::wire::query_result(items, total, 0))
}

/// `GET /Tags` — LIB-C6: tags (free-form labels) as entity rows. Lists
/// every tag with its item count, name-ordered, `Id` = the 32-hex tag
/// wire id (= `tags.wire_id` = `tag_id_for(name)`), so a client click
/// routes to `/Items?ParentId=<tag id>` which `restrict_to_parent`
/// resolves via the `item_tags` indexed join. Unlike /Genres there is no
/// backfill (no legacy tag column on media_items); tags come from the
/// scanner wire-in of MetadataResult.tags + the manual add/remove
/// endpoints.
async fn list_tags(
    state: web::Data<AppState>,
    user: AuthUser,
) -> Result<impl Responder, actix_web::Error> {
    use pharos_core::TagStore;
    let rows = state
        .stores
        .tags_with_counts()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let rows = visible_entity_rows(
        &state,
        &user.0,
        EntityKind::Tag,
        rows,
        |tc| (&tc.tag.wire_id, tc.item_count),
        |w| {
            let state = state.clone();
            async move { state.stores.item_ids_for_tag(&w).await }
        },
    )
    .await
    .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let items: Vec<SynthItemDto> = rows
        .iter()
        // B69 — "Tag" is NOT a kotlin BaseItemKind (crashes the strict SDK's
        // enum decode). A tag surfaces as a browsable "Folder" of its tagged
        // items — a valid BaseItemKind.
        .map(|(tc, count)| SynthItemDto {
            child_count: Some(*count),
            ..SynthItemDto::folder(
                tc.tag.wire_id.clone(),
                tc.tag.name.clone(),
                state.server_id.clone(),
                ItemType::Folder.as_wire(),
            )
        })
        .collect();
    let total = items.len() as u32;
    Ok(crate::api::jellyfin::wire::query_result(items, total, 0))
}

/// `POST /Items/{id}/Tags` — LIB-C6 manual mutation: add the `Tags` to the
/// item's `item_tags` set WITHOUT clobbering tags it already carries
/// (incremental). The path id is a numeric media id (the item being
/// tagged); `Tags` is a comma/pipe-separated label list. 404 when no
/// media item carries that id. Returns 204 (Jellyfin's metadata-mutation
/// shape).
async fn item_tags_add(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
    q: CiQuery<TagMutateQuery>,
) -> Result<impl Responder, actix_web::Error> {
    crate::api::jellyfin::admin::require_admin(&user)?;
    use pharos_core::{MediaStore, TagStore};
    let id = parse_media_id(&path.into_inner())?;
    // V-spirit: reject a tag mutation against a non-existent item rather
    // than silently creating an orphan join row.
    state
        .stores
        .get(id)
        .await
        .map_err(|_| error::ErrorNotFound("item not found"))?;
    let names = split_tag_csv(q.tags.as_deref());
    state
        .stores
        .add_item_tags(id, &names)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    Ok(HttpResponse::NoContent().finish())
}

/// `DELETE /Items/{id}/Tags` — LIB-C6 manual mutation: remove the `Tags`
/// from the item's `item_tags` set, leaving the rest intact. The tag rows
/// stay (they may serve other items); only the join links drop. 404 when
/// no media item carries that id. Returns 204.
async fn item_tags_remove(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
    q: CiQuery<TagMutateQuery>,
) -> Result<impl Responder, actix_web::Error> {
    crate::api::jellyfin::admin::require_admin(&user)?;
    use pharos_core::{MediaStore, TagStore};
    let id = parse_media_id(&path.into_inner())?;
    state
        .stores
        .get(id)
        .await
        .map_err(|_| error::ErrorNotFound("item not found"))?;
    let names = split_tag_csv(q.tags.as_deref());
    state
        .stores
        .remove_item_tags(id, &names)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    Ok(HttpResponse::NoContent().finish())
}

/// Query params of `GET /Persons` (jellyfin-web's Books "Authors" tab and
/// the A-Z picker). Unknown params are ignored.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
struct PersonsQuery {
    #[serde(default)]
    parent_id: Option<String>,
    #[serde(default)]
    person_types: Option<String>,
    #[serde(default)]
    start_index: Option<u32>,
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default)]
    name_starts_with: Option<String>,
    #[serde(default)]
    name_starts_with_or_greater: Option<String>,
    #[serde(default)]
    name_less_than: Option<String>,
    #[serde(default)]
    search_term: Option<String>,
}

/// Per-person credit counts restricted to the items under `ParentId` and/or
/// the credit kinds in `PersonTypes`. `None` when neither param is present
/// (the unscoped `people_with_counts` totals apply). An unknown `ParentId`
/// yields an empty map.
async fn scoped_person_counts(
    state: &AppState,
    policy: &pharos_core::UserPolicy,
    q: &PersonsQuery,
) -> Result<Option<std::collections::HashMap<String, u32>>, actix_web::Error> {
    use pharos_core::{MediaQuery, PersonStore};
    let ise = |e: pharos_core::DomainError| error::ErrorInternalServerError(e.to_string());
    let wanted: Vec<String> = split_tag_csv(q.person_types.as_deref())
        .iter()
        .map(|t| t.to_ascii_lowercase())
        .collect();
    let parent = resolve_parent_filter(state, q.parent_id.as_deref())
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    if wanted.is_empty() && matches!(parent, ParentResolution::All) {
        return Ok(None);
    }
    let mut counts = std::collections::HashMap::new();
    if matches!(parent, ParentResolution::Empty) {
        return Ok(Some(counts));
    }
    let mut mq = MediaQuery::default();
    match &parent {
        ParentResolution::Filter(pf) => mq.parent = Some(pf.clone()),
        ParentResolution::PathPrefix(p) => mq.filters.path_prefix = Some(p.clone()),
        ParentResolution::GenreProbe(t) => mq.filters.genre_probe_token = Some(t.clone()),
        ParentResolution::All | ParentResolution::Empty => {}
    }
    apply_policy_scope(&mut mq, policy, &state.parental_ratings);
    let (items, _total) = state.stores.query(&mq).await.map_err(ise)?;
    for item in &items {
        let credits = state.stores.people_for_item(item.id).await.map_err(ise)?;
        for credit in credits {
            let kind = credit
                .kind
                .wire_type(item.kind == MediaKind::Book)
                .to_ascii_lowercase();
            if wanted.is_empty() || wanted.contains(&kind) {
                let n = counts.entry(credit.wire_id).or_insert(0u32);
                *n = n.saturating_add(1);
            }
        }
    }
    Ok(Some(counts))
}

/// `GET /Persons` — LIB-C2: people (cast & crew) as entity rows. Lists
/// people with their item count, name-ordered (case-insensitive), `Id` =
/// the 32-hex person wire id (= `people.wire_id` = `person_id_for(name)`),
/// so a client click routes to `/Items?ParentId=<person id>` which
/// `restrict_to_parent` resolves via the `item_people` indexed join.
/// `ParentId` / `PersonTypes` scope the list to people credited on the
/// items under that parent / with those credit kinds (count = scoped
/// credits); the name params and `StartIndex` / `Limit` filter and page it.
/// Unlike /Genres there is no backfill (no legacy people column).
async fn list_persons(
    state: web::Data<AppState>,
    user: AuthUser,
    q: CiQuery<PersonsQuery>,
) -> Result<impl Responder, actix_web::Error> {
    use pharos_core::PersonStore;
    let q = q.into_inner();
    let rows = state
        .stores
        .people_with_counts()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let scoped = scoped_person_counts(&state, &user.0.policy, &q).await?;
    // A ParentId or PersonTypes scope already counts over the user's items.
    let rows: Vec<(pharos_core::PersonCount, u32)> = if scoped.is_some() {
        rows.into_iter()
            .map(|pc| {
                let n = pc.item_count;
                (pc, n)
            })
            .collect()
    } else {
        visible_entity_rows(
            &state,
            &user.0,
            EntityKind::Person,
            rows,
            |pc| (&pc.person.wire_id, pc.item_count),
            |w| {
                let state = state.clone();
                async move { state.stores.item_ids_for_person(&w).await }
            },
        )
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?
    };
    let lower = |s: &Option<String>| s.as_deref().map(str::to_lowercase);
    let starts_with = lower(&q.name_starts_with);
    let or_greater = lower(&q.name_starts_with_or_greater);
    let less_than = lower(&q.name_less_than);
    let search = lower(&q.search_term);
    let mut keyed: Vec<(String, pharos_core::Person, u32)> = rows
        .into_iter()
        .filter_map(|(pc, visible_count)| {
            let count = match &scoped {
                Some(counts) => *counts.get(&pc.person.wire_id)?,
                None => visible_count,
            };
            let name = pc.person.name.to_lowercase();
            let sort_key = pc
                .person
                .sort_name
                .as_deref()
                .unwrap_or(&pc.person.name)
                .to_lowercase();
            let keep = starts_with.as_deref().is_none_or(|p| name.starts_with(p))
                && or_greater.as_deref().is_none_or(|p| sort_key.as_str() >= p)
                && less_than.as_deref().is_none_or(|p| sort_key.as_str() < p)
                && search.as_deref().is_none_or(|p| name.contains(p));
            keep.then_some((sort_key, pc.person, count))
        })
        .collect();
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    let total = u32::try_from(keyed.len()).unwrap_or(u32::MAX);
    let start = q.start_index.unwrap_or(0);
    let take = q.limit.map_or(usize::MAX, |l| l as usize);
    let items: Vec<serde_json::Value> = keyed
        .into_iter()
        .skip(start as usize)
        .take(take)
        .map(|(_, person, count)| person_dto(&state, person, count))
        .collect();
    Ok(crate::api::jellyfin::wire::query_result(
        items, total, start,
    ))
}

/// `GET /Persons/{id}` — LIB-C2: a single Person item resolved by its
/// wire id. 404 when no person row carries that wire id.
async fn get_person(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> Result<impl Responder, actix_web::Error> {
    use pharos_core::PersonStore;
    // B92 — canonicalise the dashed person wire id the kotlin SDK sends, else
    // `/Persons/{id}` 404s (the person store matches wire_id exactly).
    let wire_id = canonical_wire_id(&path.into_inner()).into_owned();
    let person = state
        .stores
        .person_by_wire_id(&wire_id)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?
        .ok_or_else(|| error::ErrorNotFound("not found"))?;
    // Count how many items credit this person so the detail tile renders
    // "appears in N items" consistently with the list.
    let ise = |e: pharos_core::DomainError| error::ErrorInternalServerError(e.to_string());
    let count = match visible_entity(&state, &user.0, EntityKind::Person, &wire_id)
        .await
        .map_err(ise)?
    {
        EntityView::All => {
            let ids = state
                .stores
                .item_ids_for_person(&wire_id)
                .await
                .map_err(ise)?;
            u32::try_from(ids.len()).unwrap_or(u32::MAX)
        }
        EntityView::Visible(items) => u32::try_from(items.len()).unwrap_or(u32::MAX),
        EntityView::Hidden => return Err(error::ErrorNotFound("not found")),
    };
    Ok(crate::api::jellyfin::wire::json(&person_dto(
        &state, person, count,
    )))
}

/// Shared Person item JSON. The Jellyfin Person item is an `IsFolder`
/// view (clicking it lists the person's filmography via ParentId). When
/// a headshot URL is recorded, advertise a `Primary` image tag so the
/// client requests `/Items/{id}/Images/Primary`.
fn person_dto(state: &AppState, person: pharos_core::Person, item_count: u32) -> serde_json::Value {
    // A stable tag derived from the wire id; the image branch resolves the
    // recorded thumb_url for this person id. Empty map (no headshot) still emits
    // "ImageTags": {} to match the prior literal.
    let mut image_tags = std::collections::BTreeMap::new();
    if person.thumb_url.is_some() {
        image_tags.insert("Primary".to_string(), person.wire_id.clone());
    }
    // B78/V38 — typed SynthItemDto, serialized to keep the Value return.
    serde_json::to_value(SynthItemDto {
        child_count: Some(item_count),
        image_tags: Some(image_tags),
        ..SynthItemDto::folder(
            person.wire_id.clone(),
            person.name.clone(),
            state.server_id.clone(),
            "Person",
        )
    })
    .unwrap_or(serde_json::Value::Null)
}

/// Every box set with its member count as `user` sees it; one with no
/// visible member is left out (V200).
async fn visible_collections(
    state: &web::Data<AppState>,
    user: &pharos_core::User,
) -> Result<Vec<(pharos_core::CollectionCount, u32)>, actix_web::Error> {
    use pharos_core::CollectionStore;
    let ise = |e: pharos_core::DomainError| error::ErrorInternalServerError(e.to_string());
    let rows = state.stores.collections_with_counts().await.map_err(ise)?;
    visible_entity_rows(
        state,
        user,
        EntityKind::Collection,
        rows,
        |cc| (&cc.collection.wire_id, cc.item_count),
        |w| {
            let state = state.clone();
            async move { state.stores.collection_items(&w).await }
        },
    )
    .await
    .map_err(ise)
}

/// `GET /Collections` — LIB-C5: collections / box sets as entity rows.
/// Lists every box set with its member count, name-ordered, `Id` = the
/// 32-hex collection wire id (= `collections.wire_id` =
/// `collection_id_for(name)`), so a client click routes to
/// `/Items?ParentId=<collection id>` which `restrict_to_parent` resolves
/// via the `collection_items` indexed join (members in `sort_order`).
async fn list_collections(
    state: web::Data<AppState>,
    user: AuthUser,
) -> Result<impl Responder, actix_web::Error> {
    let items: Vec<serde_json::Value> = visible_collections(&state, &user.0)
        .await?
        .iter()
        .map(|(cc, count)| collection_dto(&state, &cc.collection, *count))
        .collect();
    let total = items.len() as u32;
    Ok(crate::api::jellyfin::wire::query_result(items, total, 0))
}

/// `GET /Items/{itemId}/Collections` (Jellyfin 12) — the box sets that
/// contain one item. Membership is looked up per collection through
/// `collection_items`, the same join `/Items?ParentId=<collection id>`
/// uses. A real item in no box set yields an empty result; an unknown
/// item id is 404, as in Jellyfin. Synthesised ids (series, library,
/// box set) are never box-set members, so they yield an empty result.
async fn item_collections(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> Result<impl Responder, actix_web::Error> {
    use pharos_core::CollectionStore;
    let raw = path.into_inner();
    let canonical = canonical_wire_id(&raw);
    let mut items: Vec<serde_json::Value> = Vec::new();
    if let Some(id) = pharos_jellyfin_api::dto::parse_item_id(canonical.as_ref()) {
        crate::api::jellyfin::require_item_access(&state, &user.0, id, "item").await?;
        state.stores.get(id).await.map_err(|e| match e {
            pharos_core::DomainError::NotFound(_) => error::ErrorNotFound("not found"),
            other => error::ErrorInternalServerError(other.to_string()),
        })?;
        for (cc, count) in &visible_collections(&state, &user.0).await? {
            let members = state
                .stores
                .collection_items(&cc.collection.wire_id)
                .await
                .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
            if members.contains(&id) {
                items.push(collection_dto(&state, &cc.collection, *count));
            }
        }
    }
    let total = items.len() as u32;
    Ok(crate::api::jellyfin::wire::query_result(items, total, 0))
}

/// Manual-CRUD create/add/remove query: `Name` (create only) + `Ids`
/// (comma-separated numeric media ids). Matches Jellyfin's
/// `POST /Collections?Name=&Ids=` and `/Collections/{id}/Items?Ids=`.
#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
struct CollectionMutateQuery {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    ids: Option<String>,
}

/// Parse a comma-separated `Ids=` into numeric media ids, dropping the
/// 32-hex synth-id namespace (anything that doesn't parse as a u64 ≤ the
/// 20-digit bound) so a stray wire id never collides with a numeric id.
pub(crate) fn parse_id_csv(raw: Option<&str>) -> Vec<u64> {
    raw.map(|s| {
        s.split(',')
            .map(str::trim)
            // ≤36 admits the dashed-GUID form; the old ≤20 guard (decimal
            // u64) silently dropped the canonical 32-hex ids (B15).
            .filter(|t| !t.is_empty() && t.len() <= 36)
            .filter_map(pharos_jellyfin_api::dto::parse_item_id)
            .collect()
    })
    .unwrap_or_default()
}

/// LIB-C6 manual tag mutation query: `Tags` (comma/pipe-separated label
/// names). Matches Jellyfin's `POST /Items/{id}/Tags?Tags=a,b`.
#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
struct TagMutateQuery {
    #[serde(default)]
    tags: Option<String>,
}

/// Parse the numeric media id off an `/Items/{id}/...` path segment. A
/// 32-hex synth id (or any non-numeric / over-long token) is rejected as
/// 400 — tag mutation targets a real media row, never an aggregate id.
fn parse_media_id(raw: &str) -> Result<u64, actix_web::Error> {
    // parse_item_id accepts the canonical 32-hex GUID, dashed, and legacy
    // decimal forms — and still rejects 32-hex SYNTH ids (non-zero high
    // half → None), preserving this guard's aggregate-id rejection.
    pharos_jellyfin_api::dto::parse_item_id(raw)
        .ok_or_else(|| error::ErrorBadRequest("invalid item id"))
}

/// Split a `Tags=` value into individual tag names — accept both `|`
/// (Jellyfin's wire convention) and `,`, trimming and dropping blanks.
fn split_tag_csv(raw: Option<&str>) -> Vec<String> {
    raw.map(|s| {
        s.split(['|', ','])
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect()
    })
    .unwrap_or_default()
}

/// `POST /Collections` — LIB-C5 manual CRUD: create a box set named
/// `Name`, optionally seeded with the `Ids` members (in request order).
/// Returns the new BoxSet item (its `Id` is the collection wire id) so
/// the client routes straight into it — matching Jellyfin's create shape.
async fn create_collection(
    state: web::Data<AppState>,
    user: AuthUser,
    q: CiQuery<CollectionMutateQuery>,
) -> Result<impl Responder, actix_web::Error> {
    crate::api::jellyfin::admin::require_admin(&user)?;
    use pharos_core::CollectionStore;
    let name = q
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| error::ErrorBadRequest("Name is required"))?;
    let ids = parse_id_csv(q.ids.as_deref());
    let collection = state
        .stores
        .create_collection(name, &ids)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let count = state
        .stores
        .collection_items(&collection.wire_id)
        .await
        .map(|m| m.len() as u32)
        .unwrap_or(ids.len() as u32);
    Ok(crate::api::jellyfin::wire::json(&collection_dto(
        &state,
        &collection,
        count,
    )))
}

/// `POST /Collections/{id}/Items` — LIB-C5 manual CRUD: add the `Ids`
/// members to the box set named by the wire id. 404 when the wire id
/// matches no collection. Returns 204 (Jellyfin's add-items shape).
async fn collection_items_add(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
    q: CiQuery<CollectionMutateQuery>,
) -> Result<impl Responder, actix_web::Error> {
    crate::api::jellyfin::admin::require_admin(&user)?;
    use pharos_core::CollectionStore;
    // B92 — canonicalise the dashed collection wire id the kotlin SDK sends.
    let wire_id = canonical_wire_id(&path.into_inner()).into_owned();
    let ids = parse_id_csv(q.ids.as_deref());
    let added = state
        .stores
        .add_collection_items(&wire_id, &ids)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    if added.is_none() {
        return Err(error::ErrorNotFound("collection not found"));
    }
    Ok(HttpResponse::NoContent().finish())
}

/// `DELETE /Collections/{id}/Items` — LIB-C5 manual CRUD: remove the
/// `Ids` members from the box set named by the wire id. 404 when the wire
/// id matches no collection. Returns 204 (Jellyfin's remove-items shape).
async fn collection_items_remove(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
    q: CiQuery<CollectionMutateQuery>,
) -> Result<impl Responder, actix_web::Error> {
    crate::api::jellyfin::admin::require_admin(&user)?;
    use pharos_core::CollectionStore;
    // B92 — canonicalise the dashed collection wire id the kotlin SDK sends.
    let wire_id = canonical_wire_id(&path.into_inner()).into_owned();
    let ids = parse_id_csv(q.ids.as_deref());
    let removed = state
        .stores
        .remove_collection_items(&wire_id, &ids)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    if removed.is_none() {
        return Err(error::ErrorNotFound("collection not found"));
    }
    Ok(HttpResponse::NoContent().finish())
}

/// Shared BoxSet item JSON. A Jellyfin collection is an `IsFolder`
/// BoxSet view — clicking it lists the members via
/// `/Items?ParentId=<wire id>`. The `Id` is the collection wire id so the
/// id round-trips byte-identically through the ParentId pivot and the
/// `/Items/{id}` BoxSet short-circuit.
fn collection_dto(
    state: &AppState,
    collection: &pharos_core::Collection,
    item_count: u32,
) -> serde_json::Value {
    // B78/V38 — typed SynthItemDto, serialized to keep the Value return.
    serde_json::to_value(SynthItemDto {
        child_count: Some(item_count),
        collection_type: Some("boxsets"),
        overview: collection
            .overview
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        image_tags: Some(Default::default()),
        backdrop_image_tags: Some(Vec::new()),
        genres: Some(Vec::new()),
        tags: Some(Vec::new()),
        ..SynthItemDto::folder(
            collection.wire_id.clone(),
            collection.name.clone(),
            state.server_id.clone(),
            ItemType::BoxSet.as_wire(),
        )
    })
    .unwrap_or(serde_json::Value::Null)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
struct NextUpQuery {
    #[serde(default)]
    user_id: Option<String>,
    /// When a Series detail page requests Next Up it passes `SeriesId`;
    /// scope the result to that one series. Absent on the home-screen
    /// "Next Up" row, which wants one pick across the whole library.
    #[serde(default)]
    series_id: Option<String>,
    #[serde(default = "default_limit")]
    limit: u32,
}

/// `GET /Shows/NextUp` — per Series, return the lowest-numbered
/// Episode the user hasn't played yet. Sorted by series name; capped
/// by the client's `Limit`. Driven entirely by the persisted
/// SeriesInfo + UserItemData — no extra columns needed.
async fn shows_next_up(
    state: web::Data<AppState>,
    user: AuthUser,
    q: CiQuery<NextUpQuery>,
) -> Result<impl Responder, actix_web::Error> {
    let page =
        crate::services::library::next_up(&state, &user.0, q.series_id.as_deref(), Some(q.limit))
            .await
            .map_err(|e| match e {
                crate::services::library::ListError::Hidden(hidden) => {
                    crate::api::jellyfin::access_error(hidden)
                }
                crate::services::library::ListError::Store(e) => {
                    error::ErrorInternalServerError(e.to_string())
                }
            })?;
    let dtos: Vec<BaseItemDto> = page
        .items
        .iter()
        .map(|(item, ud)| {
            BaseItemDto::from_domain_with_user_data(item, &state.server_id, *ud)
                .with_converted_book(
                    crate::book_convert::converted_book_path(state.books.as_ref(), item).as_deref(),
                )
                .with_trickplay(
                    &item.probe,
                    &state.generated_trickplay_widths(item.id),
                    state.trickplay_interval_ms,
                )
        })
        .collect();
    let _ = q.user_id; // kept for future per-user scoping
    Ok(crate::api::jellyfin::wire::query_result(
        dtos, page.total, page.start,
    ))
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "snake_case", default)]
struct ShowsEpisodesQuery {
    /// Scope to a single season (jellyfin-web passes this when a season is
    /// selected). Absent → every episode of the series.
    season_id: Option<String>,
    user_id: Option<String>,
    limit: Option<u32>,
    /// Offset into the (season-, episode-)ordered list. jellyfin-web pages the
    /// episode list on scroll; ignoring this returned the SAME items from the
    /// top for every page, so the client appended duplicates (ep1…ep23, then
    /// ep1, ep23, … again).
    start_index: Option<u32>,
    /// Window the list to start AT this item id (jellyfin-web's "episodes from
    /// the next-up episode" on the series page). Applied after ordering, before
    /// `Limit`. Takes precedence over `StartIndex` when both are present.
    start_item_id: Option<String>,
}

/// Resolve the `[start, end)` slice of the ordered episode list for one page.
/// `StartItemId` (jellyfin-web's "episodes from the next-up item") wins over
/// `StartIndex`; an unknown id falls back to the top rather than an empty page.
/// `Limit` bounds the count. Pure so the paging logic is unit-tested without the
/// handler's `AppState`. The bug this fixes: ignoring `StartIndex` returned the
/// SAME items from the top for every page, so a scrolling client appended
/// duplicates (ep1…ep23, then ep1, ep23, … again).
fn resolve_episode_window(
    ids: &[String],
    start_index: Option<u32>,
    start_item_id: Option<&str>,
    limit: Option<u32>,
) -> std::ops::Range<usize> {
    let len = ids.len();
    let start = if let Some(want) = start_item_id {
        ids.iter().position(|id| id == want).unwrap_or(0)
    } else {
        (start_index.unwrap_or(0) as usize).min(len)
    };
    let take = limit.map(|l| l.max(1) as usize).unwrap_or(usize::MAX);
    let end = start.saturating_add(take).min(len);
    start..end
}

/// `GET /Shows/{id}/Episodes` — the episodes of a series (optionally one
/// season), ordered by (season, episode). jellyfin-web's series/season pages
/// and its "play next episode" resolution both drive off this; without it the
/// series page 404s and playback can't pick an episode.
async fn shows_episodes(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
    q: CiQuery<ShowsEpisodesQuery>,
) -> Result<impl Responder, actix_web::Error> {
    use crate::api::jellyfin::dto::{season_id_for_key, series_id_for_key};
    // B85 — the Android TV kotlin SDK re-serialises the synth series/season
    // ids dashed (`5fe55c65-1a0f-…`); every comparison below is against the
    // dashless `series_id_for_key` / `season_id_for_key` hash, so canonicalise
    // both the path series id and the `?SeasonId=` filter or the whole rail
    // comes back empty (a show that won't open its season list, B85).
    let series_id = canonical_wire_id(&path.into_inner()).into_owned();
    let season_filter = q
        .season_id
        .as_deref()
        .map(|s| canonical_wire_id(s).into_owned());
    let all = state
        .list_items_cached()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let ids: Vec<u64> = all.iter().map(|i| i.id).collect();
    let user_data = state
        .stores
        .user_data_bulk(user.0.id, &ids)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let mut eps: Vec<(usize, &MediaItem)> = all
        .iter()
        .enumerate()
        .filter(|(_, item)| matches!(item.kind, MediaKind::Episode))
        .filter(|(_, item)| {
            item.series.as_ref().is_some_and(|s| {
                series_id_for_key(s.identity_folder(), &s.series_name) == series_id
            })
        })
        .filter(|(_, item)| {
            let Some(want) = season_filter.as_deref() else {
                return true;
            };
            item.series.as_ref().is_some_and(|s| {
                s.season_number.is_some_and(|n| {
                    season_id_for_key(s.identity_folder(), &s.series_name, n) == want
                })
            })
        })
        .collect();
    crate::services::access::retain_visible(&state, &user.0, &mut eps, |e| e.1.id, "series")
        .await
        .map_err(crate::api::jellyfin::access_error)?;
    eps.sort_by_key(|(_, e)| {
        let s = e.series.as_ref().and_then(|s| s.season_number).unwrap_or(0);
        let n = e
            .series
            .as_ref()
            .and_then(|s| s.episode_number)
            .unwrap_or(0);
        (s, n)
    });
    // TotalRecordCount is the full ordered set — computed BEFORE windowing so
    // the client can page correctly (reporting the truncated count made it
    // request past the real end and re-append the same items).
    let total = eps.len() as u32;
    // Canonical wire ids; window matching normalizes the client's
    // StartItemId to the same form below.
    let ids: Vec<String> = eps
        .iter()
        .map(|(_, e)| pharos_jellyfin_api::dto::wire_item_id(e.id))
        .collect();
    // Normalize the client's StartItemId to the canonical wire form so a
    // legacy-decimal id still matches the hex ids in `ids`.
    let start_item_canonical = q
        .start_item_id
        .as_deref()
        .and_then(pharos_jellyfin_api::dto::parse_item_id)
        .map(pharos_jellyfin_api::dto::wire_item_id);
    let window = resolve_episode_window(
        &ids,
        q.start_index,
        start_item_canonical.as_deref(),
        q.limit,
    );
    let start = window.start;
    let page = eps.get(window).unwrap_or(&[]);
    // ADR-0062 — each episode's description in the language the user picked.
    let overviews = crate::services::metadata_text::episode_overviews(
        &state,
        user.0.id,
        page.iter().map(|(_, item)| *item),
    )
    .await;
    let dtos: Vec<BaseItemDto> = page
        .iter()
        .map(|(idx, item)| {
            let ud = user_data.get(*idx).copied().unwrap_or_default();
            let mut dto = BaseItemDto::from_domain_with_user_data(item, &state.server_id, ud);
            if let Some(text) = overviews.get(&item.id) {
                dto.overview = Some(text.clone());
            }
            dto.with_converted_book(
                crate::book_convert::converted_book_path(state.books.as_ref(), item).as_deref(),
            )
            .with_trickplay(
                &item.probe,
                &state.generated_trickplay_widths(item.id),
                state.trickplay_interval_ms,
            )
        })
        .collect();
    let _ = q.user_id.as_deref();
    Ok(crate::api::jellyfin::wire::query_result(
        dtos,
        total,
        start as u32,
    ))
}

/// `GET /Shows/{id}/Seasons` — the distinct seasons of a series as synthetic
/// Season folder items, ordered by season number.
async fn shows_seasons(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> Result<impl Responder, actix_web::Error> {
    use crate::api::jellyfin::dto::series_id_for_key;
    use std::collections::BTreeMap;
    // B85 — canonicalise the dashed synth id the kotlin SDK sends (else the
    // season list is empty and the show won't open on Android TV).
    let series_id = canonical_wire_id(&path.into_inner()).into_owned();
    let all = state
        .list_items_cached()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    // One representative SeriesInfo per season number (BTreeMap → ascending),
    // plus the episode count per season (B93 — the Season DTO's ChildCount).
    let mut episodes: Vec<&MediaItem> = all
        .iter()
        .filter(|item| matches!(item.kind, MediaKind::Episode))
        .filter(|item| {
            item.series.as_ref().is_some_and(|s| {
                series_id_for_key(s.identity_folder(), &s.series_name) == series_id
            })
        })
        .collect();
    crate::services::access::retain_visible(&state, &user.0, &mut episodes, |e| e.id, "series")
        .await
        .map_err(crate::api::jellyfin::access_error)?;
    let mut seasons: BTreeMap<u32, (&MediaItem, &pharos_core::SeriesInfo)> = BTreeMap::new();
    let mut episode_counts: BTreeMap<u32, u32> = BTreeMap::new();
    for (episode, series) in episodes
        .iter()
        .filter_map(|e| e.series.as_ref().map(|s| (*e, s)))
    {
        let Some(n) = series.season_number else {
            continue;
        };
        seasons.entry(n).or_insert((episode, series));
        *episode_counts.entry(n).or_insert(0) += 1;
    }
    let course_roots = state.course_roots();
    let items: Vec<serde_json::Value> = seasons
        .iter()
        .map(|(n, (episode, series))| {
            season_dto(
                &state.server_id,
                series,
                *n,
                &season_name(episode, *n, &course_roots),
                episode_counts.get(n).copied().unwrap_or(0),
            )
        })
        .collect();
    let total = items.len() as u32;
    Ok(crate::api::jellyfin::wire::query_result(items, total, 0))
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct PlaybackInfoBody {
    device_profile: Option<DeviceProfile>,
    /// Audio/subtitle track picks jellyfin-web sends when the user switches
    /// tracks on a TRANSCODED stream: it re-POSTs PlaybackInfo with the new
    /// index in the `playbackInfoDto` BODY (not the query string) and reloads
    /// the returned TranscodingUrl. Threaded into the transcode URL below so
    /// the reloaded stream actually carries the chosen track. Subtitle uses
    /// `i64` because Jellyfin's "off" sentinel is `-1`.
    audio_stream_index: Option<u32>,
    subtitle_stream_index: Option<i64>,
    /// jellyfin-web sends these `false` to force a transcode after a
    /// direct-play failure. Absent means allowed.
    enable_direct_play: Option<bool>,
    enable_direct_stream: Option<bool>,
    enable_transcoding: Option<bool>,
    allow_video_stream_copy: Option<bool>,
    allow_audio_stream_copy: Option<bool>,
    /// The edition picked in the version selector. jellyfin-web sends it here;
    /// the SDK may send it as a query parameter instead.
    media_source_id: Option<String>,
}

fn playback_switches_from_body(b: &PlaybackInfoBody) -> PlaybackSwitches {
    let allowed = |v: Option<bool>| v != Some(false);
    PlaybackSwitches {
        direct_play: allowed(b.enable_direct_play),
        direct_stream: allowed(b.enable_direct_stream),
        transcoding: allowed(b.enable_transcoding),
        video_copy: allowed(b.allow_video_stream_copy),
        audio_copy: allowed(b.allow_audio_stream_copy),
    }
}

/// Parse an IP from either a bare address (X-Forwarded-For form) or a
/// `host:port` / `[v6]:port` socket string (actix peer-addr form).
pub(crate) fn parse_client_ip(s: &str) -> Option<std::net::IpAddr> {
    let t = s.trim();
    if let Ok(ip) = t.parse::<std::net::IpAddr>() {
        return Some(ip);
    }
    t.parse::<std::net::SocketAddr>().ok().map(|sa| sa.ip())
}

/// True when `ip` is a public (WAN) address — i.e. NOT loopback, private
/// (RFC1918 / ULA), link-local, unspecified, or carrier-grade-NAT / mesh-VPN
/// shared space (100.64/10, commonly Tailscale — treated as LAN-speed).
pub(crate) fn ip_is_remote(ip: &std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            // 100.64.0.0/10 — CGNAT / shared address space (Tailscale et al.).
            let cgnat = v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1]);
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || cgnat)
        }
        std::net::IpAddr::V6(v6) => {
            // IPv4-mapped (::ffff:a.b.c.d) → judge by the embedded v4.
            if let Some(v4) = v6.to_ipv4_mapped() {
                return ip_is_remote(&std::net::IpAddr::V4(v4));
            }
            if v6.is_loopback() || v6.is_unspecified() {
                return false;
            }
            let seg0 = v6.segments()[0];
            let ula = (seg0 & 0xfe00) == 0xfc00; // fc00::/7 unique-local
            let link_local = (seg0 & 0xffc0) == 0xfe80; // fe80::/10
            !(ula || link_local)
        }
    }
}

/// Whether the request came from a remote (WAN) client, honouring the
/// ingress's `X-Forwarded-For` (actix `realip_remote_addr`). An unresolvable
/// address is treated as LOCAL — we never want to spuriously throttle a LAN
/// viewer we simply couldn't parse.
pub(crate) fn client_is_remote(req: &actix_web::HttpRequest) -> bool {
    req.connection_info()
        .realip_remote_addr()
        .and_then(parse_client_ip)
        .map(|ip| ip_is_remote(&ip))
        .unwrap_or(false)
}

/// Extract `key`'s value from a raw query string, case-insensitively,
/// treating an empty value as absent (same rule the audio/subtitle
/// track-selection forwarding in `playback_info` uses).
pub(crate) fn query_param<'a>(query_string: &'a str, key: &str) -> Option<&'a str> {
    query_string
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v)
        .filter(|v| !v.is_empty())
}

async fn playback_info(
    state: web::Data<AppState>,
    user: AuthUser,
    req: actix_web::HttpRequest,
    path: web::Path<String>,
    body: Option<web::Json<PlaybackInfoBody>>,
) -> Result<impl Responder, actix_web::Error> {
    let id_str = path.into_inner();
    // The token that authenticated THIS request: the play session it mints
    // ends with it (B256). It never goes into a URL: the PlaySessionId every
    // transcode, subtitle and font URL carries is their credential (V1050).
    let token = crate::api::jellyfin::auth_extractor::extract_token(&req).unwrap_or_default();
    let id: u64 = pharos_jellyfin_api::dto::parse_item_id(&id_str)
        .ok_or_else(|| error::ErrorBadRequest("invalid id"))?;
    // Canonical wire form regardless of which shape the caller sent —
    // TranscodingUrl / MediaSource.Id must round-trip consistently.
    let id_str = pharos_jellyfin_api::dto::wire_item_id(id);
    crate::api::jellyfin::require_item_access(&state, &user.0, id, "playback").await?;
    let body = body.map(web::Json::into_inner);
    let requested_source = crate::api::jellyfin::media_source::requested_id(req.query_string())
        .or_else(|| body.as_ref().and_then(|b| b.media_source_id.clone()));
    let item = state.stores.get(id).await.map_err(|e| match e {
        pharos_core::DomainError::NotFound(_) => error::ErrorNotFound("not found"),
        other => error::ErrorInternalServerError(other.to_string()),
    })?;
    let edition_name =
        crate::api::jellyfin::media_source::classify(&item, requested_source.as_deref())
            .1
            .and_then(|alt| alt.name.clone());
    let item = crate::api::jellyfin::media_source::select(
        crate::api::jellyfin::media_source::Route::PlaybackInfo,
        item,
        requested_source.as_deref(),
    );
    // A request for one edition is answered with that edition alone, negotiated
    // against its own probe, under the id the client asked for. Every URL handed
    // back names it, or the stream and playlists would read the item's own file.
    let source_id = match &item.edition {
        Some(e) => format!("{id_str}-{e}"),
        None => id_str.clone(),
    };
    let source_param = match &item.edition {
        Some(_) => format!("&MediaSourceId={source_id}"),
        None => String::new(),
    };
    // 004-books / FR-010 — a book leaves here WITHOUT entering codec
    // negotiation. Returned before the trickplay nudge, the subtitle warm and
    // the device-profile evaluation below, because none of them mean anything
    // for an epub and the subtitle warm would cold-demux a file ffmpeg cannot
    // read at all.
    //
    // MediaSources is EMPTY rather than absent (R9): jellyfin-web iterates these
    // arrays without null guards. With nothing in it there is no source id, so
    // no client can construct /Videos/{id}/stream or a TranscodingUrl for a
    // book — which is the actual goal. PlaySessionId is still issued because the
    // client uses it for progress reporting, and a book DOES report read
    // position (FR-009).
    if matches!(item.kind, MediaKind::Book) {
        let resume_ticks = match state.stores.get_user_data(user.0.id, id).await {
            Ok(ud) if !ud.played => ud.last_played_position_ticks,
            _ => 0,
        };
        tracing::debug!(
            media.id = id,
            path = %item.path.display(),
            "playbackinfo: book, no playable source offered"
        );
        return Ok(crate::api::jellyfin::wire::json(&PlaybackInfoResponseDto {
            media_sources: Vec::new(),
            play_session_id: uuid::Uuid::new_v4().simple().to_string(),
            start_position_ticks: resume_ticks,
            error_code: None,
        }));
    }
    // Bump this show to the front of the background trickplay pre-generator —
    // it (and the rest of its series) is about to be watched, so its scrub
    // previews should be built first. Best-effort; a full queue never blocks.
    if let Some(tx) = &state.trickplay_priority {
        let _ = tx.send(id);
    }
    // Warm THIS item's text subtitles NOW, ungated, so extraction starts the
    // moment playback is negotiated — seconds before the client toggles subs.
    // The gated library warm-all parks during active playback, so an
    // un-warmed title's first Stream.vtt/js/ass would otherwise cold-demux the
    // whole file (~seconds–30s) and the client gives up (the "swap away and
    // back to make a sub work" symptom — the retry hits the now-warm cache).
    // Idempotent: the persistent cache skips already-warm tracks instantly.
    crate::library_watch::spawn_warm_item_subtitles(state.clone(), id);
    // P4 — defensive resume offset. Clients that drive playback
    // purely from PlaybackInfo (Finamp, Jellyfin-Android-TV) never
    // see UserData.PlaybackPositionTicks via /Items/{id}; emit it
    // here too. `played=true` → no resume (Jellyfin convention:
    // already-watched items restart from 0).
    let resume_ticks = match state.stores.get_user_data(user.0.id, id).await {
        Ok(ud) if !ud.played => ud.last_played_position_ticks,
        _ => 0,
    };
    let play_session_id = uuid::Uuid::new_v4().simple().to_string();
    // The session ends with the token that negotiated it (B256).
    let holder = pharos_core::SessionHolder {
        user_id: user.0.id,
        token_id: pharos_core::TokenStore::token_id(&state.stores, &token),
    };
    let is_video = matches!(item.kind, MediaKind::Movie | MediaKind::Episode);
    let probe = &item.probe;

    // Consume the POST body once: the DeviceProfile drives negotiation, and
    // the track picks (present when jellyfin-web reloads for an audio/subtitle
    // switch) fall back into the transcode URL below.
    let (mut profile, body_audio_index, body_subtitle_index, switches) = match body {
        Some(b) => {
            let switches = playback_switches_from_body(&b);
            (
                b.device_profile.unwrap_or_default(),
                b.audio_stream_index,
                b.subtitle_stream_index,
                switches,
            )
        }
        None => (
            DeviceProfile::default(),
            None,
            None,
            PlaybackSwitches::default(),
        ),
    };
    // The client's explicit SubtitleStreamIndex pick — query string wins,
    // falling back to the POST body (jellyfin-web's track-switch reload
    // sends it only in the body). Resolved once, early, so both the
    // DirectPlay burn-downgrade below and the URL-forward predicate further
    // down act on the exact same pick — see `resolve_selected_subtitle`.
    let explicit_subtitle_index: Option<i64> =
        query_param(req.query_string(), "SubtitleStreamIndex")
            .and_then(|v| v.trim().parse::<i64>().ok())
            .or(body_subtitle_index);
    // B75 — native direct-play authenticates via a capability token, so no
    // transcode is forced on native clients; the negotiator's verdict stands
    // (see `services::playback::negotiate`).
    //
    // `is_web_client` still distinguishes the browser (self-authenticating
    // `<video src>` with api_key + JellyfinAuth cookie) from a native app for
    // the resume-offset handling below (B74): only native players replay the
    // TranscodingUrl verbatim and need StartTimeTicks baked into it.
    let is_web_client = req
        .headers()
        .get(actix_web::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ua| ua.contains("Mozilla"));

    profile.denied_audio_codecs = playback::denied_audio_codecs_for_token(&state, &token).await;
    let negotiated = playback::negotiate(
        &state,
        &item,
        &playback::NegotiateRequest {
            profile: &profile,
            switches,
            explicit_subtitle_index,
            stereo_mode: query_param(req.query_string(), "StereoMode"),
            client_is_remote: client_is_remote(&req),
            is_web_client,
            draws_images: false,
        },
    );
    let playback::Negotiated {
        ref source,
        ref container,
        ref decision,
        ref direct_play_block,
        downgrade,
        ref burn_text_indices,
        explicit_mono,
        profile_rejected_3d,
        burning_sub_per_eye,
        stereo_output,
        direct_play,
        supports_direct_stream,
        ..
    } = negotiated;

    // The query string wins; jellyfin-web's transcode track switch sends the
    // audio index only in the POST body.
    let audio_stream_index = query_param(req.query_string(), "AudioStreamIndex")
        .map(str::to_owned)
        .or_else(|| body_audio_index.map(|n| n.to_string()));
    let playback::Delivery {
        renditions,
        transcoding_url,
    } = playback::delivery(
        &negotiated,
        &playback::DeliveryRequest {
            profile: &profile,
            probe,
            item_wire_id: &id_str,
            source_param: &source_param,
            play_session_id: &play_session_id,
            audio_stream_index,
            explicit_subtitle_index,
            is_web_client,
            resume_ticks,
            transcoding: switches.transcoding,
            size_limits: super::output_size::qs_size_limits(req.query_string()),
        },
    );
    let renditions_param = renditions.join(",");
    // P9 — emitted container reflects the negotiated target when remuxing.
    let advertised_container = match &decision {
        Decision::VideoRemux {
            target_container, ..
        } => target_container.clone(),
        _ => container.clone(),
    };

    // B59 — codec-decision trace: exactly why a client got the codec it did.
    // The VP9-vs-h264 split is what breaks SyncPlay encode-sharing (a member
    // on VP9 can't share the group's warm h264 encode), so log every input to
    // the decision — the negotiated target codec, the Firefox force, whether
    // the client advertised VP9 — and the final route (vp9 fMP4 vs h264 HLS).
    let negotiated_video_codec = match &decision {
        Decision::Transcode {
            target_video_codec, ..
        } => target_video_codec.clone(),
        _ => None,
    };
    let route = match transcoding_url.as_deref() {
        Some(u) if u.contains("/master.m3u8") => "hls-master",
        Some(u) if u.contains("/universal") => "audio",
        Some(_) => "other",
        None => "direct",
    };
    // The decision itself, as a class — `route` describes the URL shape, not
    // what the negotiator resolved, and a DirectPlay that got downgraded looks
    // identical to a source that never qualified.
    let decision_kind = negotiated.decision_kind();
    let bitrate_cap = match &decision {
        Decision::Transcode {
            max_video_bitrate_bps,
            ..
        } => *max_video_bitrate_bps,
        _ => None,
    };
    // The containers this client declared it can direct-play, deduped in
    // declaration order. A container decision is a comparison between two
    // values, and logging only pharos's side made a mismatch unfalsifiable:
    // B107 was a Matroska announced to the negotiator as `webm`, and no log
    // said whether the client had ever claimed to accept `webm` — or `mkv`.
    let client_direct_play_containers = {
        let mut seen: Vec<&str> = Vec::new();
        for p in &profile.direct_play_profiles {
            if !p.kind.is_empty()
                && !p
                    .kind
                    .eq_ignore_ascii_case(if is_video { "Video" } else { "Audio" })
            {
                continue;
            }
            for c in p
                .container
                .split(',')
                .map(str::trim)
                .filter(|c| !c.is_empty())
            {
                if !seen.iter().any(|s| s.eq_ignore_ascii_case(c)) {
                    seen.push(c);
                }
            }
        }
        seen.join(",")
    };
    // Everything needed to answer "why did THIS client get THIS treatment for
    // THIS file" from one line. Carries `play_session_id` because that is the
    // key every downstream segment request repeats — without it, joining a
    // failing segment back to the decision that produced it means matching on
    // timestamps and hoping only one session was active.
    tracing::info!(
        media.id = id,
        user.name = %user.0.name,
        play_session_id = %pharos_core::secret_prefix(&play_session_id),
        is_video,
        is_web_client,
        renditions = %renditions_param,
        source.container = %source.container,
        // The RAW ffprobe alias list, beside the single token pharos derived
        // from it. ffprobe names one demuxer for a whole family ("matroska,webm"
        // for every .mkv AND every .webm), so the derived token is a CHOICE —
        // and when that choice is wrong, only the pair shows it (B107).
        source.container_probe = probe.container.as_deref().unwrap_or("?"),
        client.direct_play_containers = %client_direct_play_containers,
        source.video_codec = source.video_codec.as_deref().unwrap_or("?"),
        source.audio_codec = source.audio_codec.as_deref().unwrap_or("?"),
        source.bitrate_bps = source.bitrate_bps,
        decision = decision_kind,
        // Why direct play was ruled out, from the negotiator itself: the check
        // that rejected it and the value that failed. `downgrade` names an
        // override that fired AFTER negotiation and replaced its verdict.
        direct_play_block = direct_play_block.label(),
        direct_play_block.detail = %direct_play_block,
        downgrade = downgrade.unwrap_or("none"),
        negotiated_video_codec = negotiated_video_codec.as_deref().unwrap_or("-"),
        bitrate_cap_bps = bitrate_cap,
        route,
        "playbackinfo: playback decision"
    );
    negotiated.record();

    // V233: the MediaSource advertises the 3D layout of the bytes its delivery
    // produces. Direct play and direct stream serve the file as-is; any other
    // delivery goes through the transcoder, which flattens MVC (no H.264 MVC
    // decoder in ffmpeg) and a Mono2D packed source.
    let source_serves_file = direct_play || supports_direct_stream;
    let output_3d_of = |fmt: pharos_core::Video3DFormat, serves_file: bool| {
        if serves_file {
            pharos_transcode::Output3D::Preserved
        } else {
            pharos_transcode::Output3D::of(fmt, stereo_output)
        }
    };

    let output_3d = |fmt: pharos_core::Video3DFormat| output_3d_of(fmt, source_serves_file);

    if is_video {
        if let Some(fmt) = probe.video_3d_format {
            let output_3d_label = output_3d(fmt).label();
            let decision_3d_label = if direct_play {
                "direct_play"
            } else if supports_direct_stream {
                "direct_stream"
            } else {
                "transcode"
            };
            let reason_3d_label = playback::playback_3d_reason(
                direct_play,
                supports_direct_stream,
                explicit_mono,
                profile_rejected_3d,
                burning_sub_per_eye,
                downgrade,
                direct_play_block.label(),
            );
            metrics::counter!(
                "pharos_playback_3d_decision_total",
                "format" => fmt.wire_name(),
                "decision" => decision_3d_label,
                "stereo_output" => stereo_output.label(),
                "output" => output_3d_label,
                "reason" => reason_3d_label,
            )
            .increment(1);
            tracing::info!(
                target: "pharos::playback::3d",
                item_id = id,
                video_3d_format = fmt.wire_name(),
                decision = decision_3d_label,
                stereo_output = stereo_output.label(),
                output = output_3d_label,
                advertised_video_3d_format = output_3d(fmt)
                    .format(fmt)
                    .map_or("none", |f| f.wire_name()),
                reason = reason_3d_label,
                "resolved 3D playback decision"
            );
        }
    }

    playback::register(
        &state,
        &play_session_id,
        id,
        &negotiated,
        probe,
        holder.clone(),
    )
    .await;

    // Cold-start prewarm (a): the moment a video transcode is negotiated onto
    // the h264/mpegts master, warm its first few `main`-rung segments into the
    // cache. The client won't request segment 0 until after its bitrate probe +
    // intro/next-episode fetches, so the encode runs off the critical path and
    // the opening `fragLoadTimeOut` stall (cold ffmpeg spawn on segment 0) is
    // gone. Only when h264 is the rung the client actually starts on (every
    // real browser); a vp9-first client never touches /hls1/main, so skip it.
    crate::api::jellyfin::hls::prewarm_negotiated(
        &state,
        crate::api::jellyfin::hls::NegotiatedPrewarm {
            route: crate::api::jellyfin::hls::PrewarmRoute::Jellyfin,
            media_id: id,
            negotiated: &negotiated,
            transcoding_url: transcoding_url.as_deref(),
            renditions: &renditions,
            probe,
            holder: holder.clone(),
            play_session_id: &play_session_id,
            resume_ticks,
            fetches_as_browser: is_web_client,
            is_audio: matches!(item.kind, pharos_core::MediaKind::Audio),
            media_source_id: item.edition.is_some().then(|| source_id.clone()),
        },
    );

    let sidecars = discover_sidecars(&item.path).await;
    let sidecar_langs: Vec<Option<String>> = sidecars
        .iter()
        .map(|(p, _)| {
            p.file_name()
                .and_then(|n| n.to_str())
                .and_then(crate::api::jellyfin::subtitles::sidecar_language_from_name)
        })
        .collect();
    // burn_text_indices is computed earlier (right after the Matroska
    // downgrade) — it's needed by the DirectPlay burn-downgrade and the
    // URL-forward predicate above, in addition to this ctx.
    let ctx = SubtitleStreamCtx {
        item_id: item.id,
        sidecar_count: sidecars.len() as u32,
        sidecar_langs,
        sidecar_sdh: crate::api::jellyfin::subtitles::sidecar_sdh_flags(&sidecars),
        burn_text_indices: burn_text_indices.clone(),
        media_source_id: item.edition.as_ref().map(|_| source_id.clone()),
    };
    let mut streams = build_media_streams_with_subtitles(probe, is_video, Some(&ctx));
    let advertised_3d_format = |source_format: Option<pharos_core::Video3DFormat>,
                                serves_file: bool| {
        if !is_video {
            return None;
        }
        source_format.and_then(|f| output_3d_of(f, serves_file).format(f))
    };
    let primary_3d_format = advertised_3d_format(probe.video_3d_format, source_serves_file);
    for stream in streams.iter_mut().filter(|s| s.kind == "Video") {
        stream.video_3d_format = primary_3d_format;
    }
    // Embedded fonts → MediaAttachments so jellyfin-web hands them to
    // SubtitlesOctopus and ASS/SSA subtitles render.
    let media_attachments = build_media_attachments(
        item.id,
        item.edition.as_ref().map(|_| source_id.as_str()),
        &probe.attachments,
    );
    // Find the audio stream's actual index (or skip if there isn't one).
    // Hard-coding `1` for silent-video files made jellyfin-web's player
    // try to select a track that doesn't exist.
    // A client that names a track on THIS request has the final say, exactly as
    // for subtitles below: the pick is the user acting, not a preference.
    let explicit_audio_index: Option<u32> = query_param(req.query_string(), "AudioStreamIndex")
        .and_then(|v| v.trim().parse::<u32>().ok())
        .or(body_audio_index);
    let audio_pick =
        playback::pick_audio(&state, &user.0, &item, &streams, explicit_audio_index).await;
    let default_audio_stream_index = audio_pick.index;

    // The initial TranscodingUrl must carry the SERVER-selected audio track,
    // or the demuxed audio rendition falls to ffmpeg's default (the container's
    // first / default-disposition track). `stream_selection` above only
    // forwards a track the CLIENT named on THIS request — but on first play
    // jellyfin-web names none and trusts the server's pick (it only appends
    // `AudioStreamIndex` after a manual switch). So the pick that sets
    // `DefaultAudioStreamIndex` was shown selected in the UI while the audio
    // rendition played the default track: Film AL (three Ukrainian tracks ahead
    // of its English DTS-HD MA) selected English yet played Ukrainian; Campfire
    // (English default ahead of Japanese) selected Japanese yet played English.
    // The index is ABSOLUTE — the same form the client sends on a switch and
    // that `resolve_audio_rel` converts — so appending it is idempotent with
    // the client's own later requests (skipped once the URL already carries
    // one). Applies to every client that got a transcode URL: native players
    // use it verbatim, web re-reads it into the audio group's URL.
    let transcoding_url =
        playback::ensure_audio_index_param(transcoding_url, default_audio_stream_index);

    // From the scan that built `streams`, so each stand-in names the stream
    // listed under its index.
    let stand_ins = crate::opensubtitles::stand_in::from_sidecars(probe, &sidecars);
    let default_subtitle_stream_index = playback::pick_subtitle(
        &audio_pick,
        &streams,
        probe,
        &profile.subtitle_profiles,
        explicit_subtitle_index,
        &stand_ins,
    );

    // TranscodingSubProtocol only makes sense alongside a real TranscodingUrl.
    // Every video transcode pharos emits is now an HLS `.m3u8` surface (H.264
    // mpegts OR VP9 fMP4), driven by hls.js → SubProtocol "hls". The `.webm`
    // guard remains defensive: a progressive `<video src>` `.webm` transcode
    // must be "http" (feeding its bytes to hls.js yields manifestParsingError),
    // in case any path is re-pointed at the legacy progressive handler.
    // NEVER null: jellyfin-sdk-kotlin's MediaSourceInfo marks
    // TranscodingSubProtocol as a REQUIRED (non-nullable) MediaStreamProtocol
    // enum — a null (or absent) value fails the whole PlaybackInfo
    // deserialization in the native Android/TV apps. Real Jellyfin emits
    // "http" when not transcoding.
    let transcoding_sub_protocol = match transcoding_url.as_deref() {
        Some(u) if u.contains(".webm") => "http",
        Some(_) => "hls",
        None => "http",
    };

    // B78/V38 — typed MediaSourceInfoDto (not a json! literal): the constant /
    // required fields (V9 path-omission, the B13 non-null value set, the
    // never-null TranscodingSubProtocol enum, P17 tuning hints) live in
    // `MediaSourceInfoDto::default()`; only the item-specific fields are set
    // here. `ETag` (B75) doubles as the direct-play capability token equal to
    // PlaySessionId, disclosed only in this authenticated response.
    // B130 — jellyfin-web gates its entire media-segment fetch on this field,
    // so an item with a skippable intro/outro must say so here or the client
    // never asks and the skip button never appears. Instrumented as a decision
    // (V75's sibling): the verdict alone cannot distinguish "no segments" from
    // "never looked".
    let has_segments = crate::services::segments::any(&state, &item).await;
    tracing::debug!(
        media.id = id,
        has_segments,
        chapters = item.probe.chapters.len(),
        "playbackinfo: media segment advertisement"
    );

    let primary_source = MediaSourceInfoDto {
        id: source_id,
        container: advertised_container.clone(),
        has_segments,
        e_tag: play_session_id.clone(),
        run_time_ticks: probe.run_time_ticks(),
        size: probe.size_bytes,
        name: match &item.edition {
            Some(_) => edition_name.unwrap_or_else(|| item.title.clone()),
            None => item.title.clone(),
        },
        supports_direct_play: direct_play,
        supports_direct_stream,
        supports_transcoding: switches.transcoding,
        transcoding_url,
        transcoding_sub_protocol,
        media_streams: streams.clone(),
        media_attachments: media_attachments.clone(),
        bitrate: probe.bitrate_bps,
        default_audio_stream_index,
        default_subtitle_stream_index,
        start_position_ticks: resume_ticks,
        video_3d_format: primary_3d_format,
        ..Default::default()
    };

    // P34 — additional editions probed for this item. We don't
    // re-run negotiation per alternate (a scanner-side enrichment
    // task should land that); each row inherits the primary's
    // Decision so jellyfin-web's edition picker hands the user a
    // playable URL. Direct-play falls back to the primary's
    // container negotiation result rather than asserting the
    // alternate matches.
    let mut media_sources = Vec::with_capacity(1 + probe.alternate_sources.len());
    media_sources.push(primary_source);
    // A split film's later parts are no versions of it (V1153).
    for alt in probe.versions() {
        let alt_id = format!("{id_str}-{}", alt.id);
        // An alternate is never direct play (`Default`), so it is transcoded.
        let alt_3d_format = advertised_3d_format(alt.video_3d_format, false);
        let alt_container = alt
            .container
            .clone()
            .unwrap_or_else(|| advertised_container.clone());
        // Alternates default to transcode-only (SupportsDirect* false,
        // TranscodingUrl None, "http" sub-protocol, 0 resume) until
        // scanner-side negotiation lands — all from `Default`. `Name` carries
        // the edition label (P34); streams/attachments reuse the primary's.
        media_sources.push(MediaSourceInfoDto {
            id: alt_id,
            container: alt_container,
            run_time_ticks: alt.duration_ms.map(|ms| ms.saturating_mul(10_000)),
            size: alt.size_bytes.or(probe.size_bytes),
            name: alt.name.clone().unwrap_or_else(|| item.title.clone()),
            media_streams: streams
                .iter()
                .cloned()
                .map(|mut s| {
                    if s.kind == "Video" {
                        s.video_3d_format = alt_3d_format;
                    }
                    s
                })
                .collect(),
            media_attachments: media_attachments.clone(),
            bitrate: alt.bitrate_bps.or(probe.bitrate_bps),
            default_audio_stream_index,
            default_subtitle_stream_index,
            video_3d_format: alt_3d_format,
            ..Default::default()
        });
    }

    // V189 — subtitle and font files answer only an authenticated request,
    // and a `<track>` or font fetch cannot send a header: their URLs carry
    // the play session as the transcode URLs do, never the token (V1050).
    for source in &mut media_sources {
        let streams = source
            .media_streams
            .iter_mut()
            .filter_map(|s| s.delivery_url.as_mut());
        let fonts = source
            .media_attachments
            .iter_mut()
            .map(|a| &mut a.delivery_url);
        for url in streams.chain(fonts) {
            let sep = if url.contains('?') { '&' } else { '?' };
            url.push(sep);
            url.push_str("PlaySessionId=");
            url.push_str(&play_session_id);
        }
    }
    // P4 — top-level resume offset. jellyfin-web reads this when it didn't keep
    // a local copy of UserData.PlaybackPositionTicks.
    let playable = media_sources.first().is_some_and(|s| {
        s.supports_direct_play || s.supports_direct_stream || s.transcoding_url.is_some()
    });
    let response = PlaybackInfoResponseDto {
        media_sources,
        play_session_id: play_session_id.clone(),
        start_position_ticks: resume_ticks,
        error_code: (!playable && switches.restricts()).then_some("NoCompatibleStream"),
    };
    // B70 — the native TV crashes PARSING this 200; log the exact body (gated
    // by PHAROS_LOG_ALL_REQUESTS) so the offending field can be diffed vs the
    // kotlin model, since the client sends no usable crash report.
    if std::env::var("PHAROS_LOG_ALL_REQUESTS").as_deref() == Ok("1") {
        let body = serde_json::to_string(&response).unwrap_or_default();
        tracing::info!(media.id = id, %body, "playbackinfo response");
    }
    Ok(crate::api::jellyfin::wire::json(&response))
}

async fn list_user_items_latest(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
    q: CiQuery<ListQuery>,
) -> Result<impl Responder, actix_web::Error> {
    let user_path = path.into_inner();
    let bearer_id = user.0.id.0.simple().to_string();
    if user_path != bearer_id {
        return Err(error::ErrorForbidden("user mismatch"));
    }
    latest_items(&state, &user, &q.into_inner()).await
}

/// `GET /Items/Latest` (B67) — the path-less Latest alias the Android/Google-TV
/// app uses for its home "Latest" rows (jellyfin-web uses
/// `/Users/{id}/Items/Latest`). pharos only had the path form, so `/Items/Latest`
/// fell through to `/Items/{id}` with id="latest" → 400 "invalid id" → the TV
/// crashed building the home screen. Derives the user from the bearer.
async fn items_latest(
    state: web::Data<AppState>,
    user: AuthUser,
    q: CiQuery<ListQuery>,
) -> Result<impl Responder, actix_web::Error> {
    latest_items(&state, &user, &q.into_inner()).await
}

/// Shared core: the "Latest" items list (ParentId + IncludeItemTypes filtered),
/// returned as a RAW `BaseItemDto` array (not the ItemsResult envelope).
async fn latest_items(
    state: &AppState,
    user: &AuthUser,
    q: &ListQuery,
) -> Result<HttpResponse, actix_web::Error> {
    use crate::services::library::{LatestTile, ListError};
    let list_error = |e| match e {
        ListError::Hidden(hidden) => crate::api::jellyfin::access_error(hidden),
        ListError::Store(e) => error::ErrorInternalServerError(e.to_string()),
    };
    let kinds = parse_kind_filter(q.include_item_types.as_deref());
    let parent = q.parent_id.as_deref();
    let dto = |item: &MediaItem, ud: pharos_core::UserItemData| {
        BaseItemDto::from_domain_with_user_data(item, &state.server_id, ud)
            .with_converted_book(
                crate::book_convert::converted_book_path(state.books.as_ref(), item).as_deref(),
            )
            .with_trickplay(
                &item.probe,
                &state.generated_trickplay_widths(item.id),
                state.trickplay_interval_ms,
            )
    };
    // /Items/Latest returns a raw array, not the ItemsResult envelope.
    if q.group_items == Some(false) {
        let latest = crate::services::library::latest(state, &user.0, parent, &kinds, q.limit)
            .await
            .map_err(list_error)?;
        let dtos: Vec<BaseItemDto> = latest.iter().map(|(item, ud)| dto(item, *ud)).collect();
        return Ok(crate::api::jellyfin::wire::json(&dtos));
    }
    let tiles = crate::services::library::latest_tiles(state, &user.0, parent, &kinds, q.limit)
        .await
        .map_err(list_error)?;
    let dtos: Vec<serde_json::Value> = tiles
        .into_iter()
        .filter_map(|tile| match tile {
            LatestTile::Item(item, ud) => serde_json::to_value(dto(item.as_ref(), ud))
                .inspect_err(|e| {
                    tracing::warn!(item = item.id, error = %e, "latest: item DTO did not serialise; left out");
                })
                .ok(),
            LatestTile::Group { dto, .. } => Some(dto),
        })
        .collect();
    Ok(crate::api::jellyfin::wire::json(&dtos))
}

/// On the `/Items` path every synth short-circuit (MusicAlbum, MusicArtist,
/// Playlist, BoxSet, the show folders) has declined the request before this
/// runs, and the SQL path can only return stored kinds, so naming none of
/// them matches nothing. Naming a synthesised type gives `Unset`, which on
/// the Latest path (no short-circuits) lists every kind.
fn parse_kind_filter(include: Option<&str>) -> KindFilter {
    let Some(raw) = include.map(str::trim).filter(|s| !s.is_empty()) else {
        return KindFilter::Unset;
    };
    // Separators only (`,`, ` , `) name no token at all: nothing narrows.
    if raw.split(',').all(|t| t.trim().is_empty()) {
        return KindFilter::Unset;
    }
    let types = ItemType::parse_list(raw);
    let wanted = ItemType::stored_kinds(raw);
    if !wanted.is_empty() {
        return KindFilter::Kinds(wanted);
    }
    // `AudioBook` lands in `MatchesNothing` on purpose: audiobooks are out of
    // scope (specs/004-books), so no stored kind is one. Unknown tokens are
    // ignored (V586), so an all-unknown list also matches nothing.
    // No stored kind named. If any named type is one pharos synthesises, leave
    // the query unfiltered and let the path that understands it answer.
    if types.iter().any(|t| t.is_synthesised()) {
        KindFilter::Unset
    } else {
        KindFilter::MatchesNothing
    }
}

#[cfg(test)]
mod include_item_types_tests {
    use super::*;

    #[test]
    fn separators_only_list_is_unset_not_matches_nothing() {
        assert_eq!(parse_kind_filter(Some(",")), KindFilter::Unset);
        assert_eq!(parse_kind_filter(Some(" , ")), KindFilter::Unset);
    }

    #[test]
    fn unknown_only_list_matches_nothing() {
        assert_eq!(
            parse_kind_filter(Some("SomeFutureType")),
            KindFilter::MatchesNothing
        );
    }
}

fn split_csv(raw: Option<&str>) -> Vec<String> {
    raw.into_iter()
        .flat_map(|r| r.split(','))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

async fn user_views(
    state: web::Data<AppState>,
    user: AuthUser,
    _path: web::Path<String>,
) -> Result<impl Responder, actix_web::Error> {
    Ok(crate::api::jellyfin::wire::json(
        &synth_views_body(&state, &user.0.policy).await,
    ))
}

#[derive(serde::Deserialize)]
struct UserViewsQuery {
    #[serde(default)]
    #[allow(dead_code)]
    user_id: Option<String>,
}

async fn user_views_query(
    state: web::Data<AppState>,
    user: AuthUser,
    _q: CiQuery<UserViewsQuery>,
) -> Result<impl Responder, actix_web::Error> {
    Ok(crate::api::jellyfin::wire::json(
        &synth_views_body(&state, &user.0.policy).await,
    ))
}

/// `GET /UserViews/GroupingOptions` — the libraries jellyfin-web's home
/// settings let a user fold into one "My Media" group, as
/// `SpecialViewOptionDto[]` (`{Name, Id}`). Every library view qualifies.
async fn view_grouping_options(
    state: web::Data<AppState>,
    user: AuthUser,
    _q: CiQuery<UserViewsQuery>,
) -> Result<impl Responder, actix_web::Error> {
    Ok(crate::api::jellyfin::wire::json(
        &grouping_options(&state, &user.0.policy).await,
    ))
}

/// `GET /Users/{userId}/GroupingOptions` — the pre-10.9 spelling of
/// [`view_grouping_options`] that jellyfin-web's legacy apiclient still calls.
async fn user_view_grouping_options(
    state: web::Data<AppState>,
    user: AuthUser,
    _path: web::Path<String>,
) -> Result<impl Responder, actix_web::Error> {
    Ok(crate::api::jellyfin::wire::json(
        &grouping_options(&state, &user.0.policy).await,
    ))
}

async fn grouping_options(
    state: &AppState,
    policy: &pharos_core::UserPolicy,
) -> Vec<serde_json::Value> {
    visible_views(state, policy)
        .await
        .into_iter()
        .map(|v| serde_json::json!({ "Name": v["Name"], "Id": v["Id"] }))
        .collect()
}

/// Synthesise a `Folder`/`CollectionFolder` view per configured
/// `[media].roots` entry. The library `Id` is the stable_id of the
/// canonical root path so the same id survives restarts; jellyfin-web
/// stores it in client-side state.
///
/// Zero roots → single "All Media" placeholder so the sidebar still
/// renders (used in tests that hit `AppState::new` without roots).
async fn synth_views_body(state: &AppState, policy: &pharos_core::UserPolicy) -> serde_json::Value {
    let views = visible_views(state, policy).await;
    let count = views.len() as u32;
    serde_json::to_value(pharos_jellyfin_api::dto::ItemsResultDto {
        items: views,
        total_record_count: count,
        start_index: 0,
    })
    .unwrap_or(serde_json::Value::Null)
}

/// A `CollectionType` the kotlin SDK's enum accepts, else `null`. Jellyfin's
/// enum has no "mixed" — a mixed-content library carries a NULL CollectionType,
/// and emitting the string "mixed" crashes the strict client's enum decode (B68).
fn wire_collection_type(ct: &str) -> serde_json::Value {
    match ct {
        "mixed" | "" => serde_json::Value::Null,
        other => serde_json::Value::String(other.to_string()),
    }
}

/// The library views `policy` lets its user see (V184), as
/// `CollectionFolder` DTOs.
async fn visible_views(
    state: &AppState,
    policy: &pharos_core::UserPolicy,
) -> Vec<serde_json::Value> {
    crate::services::library::views(state, policy)
        .await
        .into_iter()
        .map(|view| {
            // B78/V38 — typed CollectionFolderDto (embeds the B68 UserData).
            serde_json::to_value(CollectionFolderDto {
                user_data: UserItemDataDto::folder(&view.id, false, 0, false),
                id: view.id,
                name: view.name,
                server_id: state.server_id.clone(),
                kind: ItemType::CollectionFolder.as_wire(),
                collection_type: wire_collection_type(view.kind.collection_type())
                    .as_str()
                    .map(str::to_string),
                media_type: "Unknown",
                is_folder: true,
                image_tags: view
                    .primary_tag
                    .map(|tag| std::collections::BTreeMap::from([("Primary".to_string(), tag)])),
            })
            .unwrap_or(serde_json::Value::Null)
        })
        .collect()
}

fn all_media_placeholder(server_id: &str) -> serde_json::Value {
    use crate::services::library::ALL_MEDIA_ID;
    serde_json::to_value(CollectionFolderDto {
        image_tags: None,
        id: ALL_MEDIA_ID.to_string(),
        name: "All Media".to_string(),
        server_id: server_id.to_string(),
        kind: ItemType::CollectionFolder.as_wire(),
        collection_type: None,
        media_type: "Unknown",
        is_folder: true,
        user_data: UserItemDataDto::folder(ALL_MEDIA_ID, false, 0, false),
    })
    .unwrap_or(serde_json::Value::Null)
}

/// 32-char hex id derived from the canonical root path — same input →
/// same id across restarts. Two roots only collide if their xxh3 hashes
/// collide (cryptographically unlikely for any realistic library
/// count).
pub fn library_id_for_root(path: &std::path::Path) -> String {
    let h = pharos_scanner::stable_id(path);
    // Pad to 32 hex chars so jellyfin-web's uuid-shaped id regex
    // accepts it (some downstream code assumes 32-hex shapes).
    format!("{h:016x}{h:016x}")
}

async fn media_folders(
    state: web::Data<AppState>,
    user: AuthUser,
) -> Result<impl Responder, actix_web::Error> {
    let views = visible_views(&state, &user.0.policy).await;
    let count = views.len() as u32;
    Ok(crate::api::jellyfin::wire::query_result(views, count, 0))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
struct ListQuery {
    #[serde(default)]
    start_index: u32,
    /// `?Limit=` page size. `None` = the client omitted it — which for a list
    /// request means "no limit, return every matching row" (Jellyfin parity).
    /// jellyfin-web sends NO Limit when its "max items per page" is set to 0
    /// (show-all mode); defaulting an absent Limit to a fixed page silently
    /// truncated the grid (the movies list stopped at "B"). A client that
    /// paginates always sends an explicit Limit, which is honoured verbatim.
    #[serde(default)]
    limit: Option<u32>,
    /// Substring of the item title; case-insensitive.
    #[serde(default)]
    search_term: Option<String>,
    /// Comma-separated Jellyfin Type names: e.g. "Movie,Episode".
    #[serde(default)]
    include_item_types: Option<String>,
    /// `/Items/Latest`: fold a series' new episodes and an album's new tracks
    /// into one tile. Jellyfin's default is to fold, so only `false` lists
    /// every item (spec 038 FR-106).
    #[serde(default)]
    group_items: Option<bool>,
    /// Comma-separated Jellyfin `Fields` the client wants hydrated on each
    /// list row (e.g. `People,Studios,Tags`). T67 — the list builder omits
    /// these join-backed arrays by default (one query per item), populating
    /// them only when explicitly requested here.
    #[serde(default)]
    fields: Option<String>,
    /// `SortName` (default), `Random`, `DateCreated` (currently same as SortName — no created-at column yet).
    #[serde(default)]
    sort_by: Option<String>,
    /// `Ascending` (default) | `Descending`.
    #[serde(default)]
    sort_order: Option<String>,
    /// Library / collection id (one per `[media].roots` entry). When
    /// present, restricts the result set to items whose stored path
    /// lives under the matching root. `00000000…0000` (the
    /// All-Media placeholder) means "no parent filter".
    #[serde(default)]
    parent_id: Option<String>,
    /// Comma-separated UserData filters. Recognised:
    /// `IsFavorite`, `IsNotFavorite`, `IsPlayed`, `IsUnplayed`,
    /// `IsResumable`. Multiple filters AND together. Unknown tokens
    /// are ignored (Jellyfin parity).
    #[serde(default)]
    filters: Option<String>,
    /// Comma-separated list of item ids. When present, restricts the
    /// result set to those items only — clients use this to refresh
    /// a batch of cached items by id. Synth ids (library / series /
    /// season / artist / album / genre) are silently dropped; only
    /// numeric ids in the store match.
    #[serde(default)]
    ids: Option<String>,
    /// Stable seed for `SortBy=Random`. Jellyfin clients pass this so
    /// pagination across a randomised list returns a consistent order
    /// (no duplicates, no holes). Absent → server derives a seed from
    /// the bearer's user id so each user's "Random" view stays stable
    /// within a browse session but differs across users.
    #[serde(default)]
    sort_seed: Option<u64>,
    /// Comma- or pipe-separated genre names. Jellyfin's wire convention
    /// uses `|` between genre names. Items whose `probe.genre` matches
    /// any of the listed names (case-insensitive) pass. Items without
    /// a genre tag are dropped when this filter is active.
    #[serde(default)]
    genres: Option<String>,
    /// LIB-C6 — comma- or pipe-separated tag names. Jellyfin's `Tags`
    /// filter is AND across the listed names: an item passes only when it
    /// carries EVERY requested tag (resolved through the `item_tags`
    /// join, not a probe column). Items without all the tags are dropped.
    #[serde(default)]
    tags: Option<String>,
    /// Letter-jump nav: jellyfin-web's A-Z chip strip sends
    /// `NameStartsWith=A`. Items whose `title` starts with the given
    /// prefix (case-insensitive) pass.
    #[serde(default)]
    name_starts_with: Option<String>,
    /// Same as `NameStartsWith` semantically, but Jellyfin's
    /// "starts-with-or-greater" letter nav uses this for everything
    /// past Z (numbers, symbols). Same handler — clients use
    /// whichever name they remember.
    #[serde(default)]
    name_starts_with_or_greater: Option<String>,
    /// Strict alphabetic upper bound — `NameLessThan=B` drops items
    /// at or after "B". Used by jellyfin-web's "0-9" letter chip
    /// when paired with NameStartsWith="0". Optional; rarely used.
    #[serde(default)]
    name_less_than: Option<String>,
    /// Inverse of `IncludeItemTypes` — drop items of any listed kind.
    /// Useful when jellyfin-web wants "everything but Episode" in a
    /// movies-only view that happens to share a parent.
    #[serde(default)]
    exclude_item_types: Option<String>,
    /// Comma-separated `Audio` / `Video`. Equivalent to filtering by
    /// MediaKind's media_type — `Video` matches Movie + Episode,
    /// `Audio` matches Audio. Real Jellyfin uses this for the
    /// audio-only / video-only library splits.
    #[serde(default)]
    media_types: Option<String>,
    /// Direct boolean shortcut. Jellyfin's "Favorites" sidebar item
    /// sometimes sends `IsFavorite=true` instead of
    /// `Filters=IsFavorite`. Behaviourally identical — folded into
    /// the same UserData lookup.
    #[serde(default)]
    is_favorite: Option<bool>,
    /// Direct boolean shortcut, sibling of `IsFavorite`. `IsPlayed=true`
    /// returns only items the user has finished; `false` returns
    /// unplayed.
    #[serde(default)]
    is_played: Option<bool>,
    /// Episode-list filters jellyfin-web uses for the season detail
    /// view. `MinIndexNumber=3` drops episodes 1-2; `MaxIndexNumber=5`
    /// drops 6+.
    #[serde(default)]
    min_index_number: Option<u32>,
    #[serde(default)]
    max_index_number: Option<u32>,
    /// `HasSubtitles=true` returns only items with at least one
    /// subtitle track (embedded or sidecar — pharos reads embedded
    /// from `probe.subtitle_tracks`). `false` returns only items
    /// without. Real Jellyfin honours both directions.
    #[serde(default)]
    has_subtitles: Option<bool>,
    /// `AudioLanguages` / `SubtitleLanguages`: comma-CSV (jellyfin-web's
    /// repeated keys are merged by `CiQuery`). OR within one list, AND
    /// across the two.
    #[serde(default)]
    audio_languages: Option<String>,
    #[serde(default)]
    subtitle_languages: Option<String>,
    /// Resolution-category booleans jellyfin-web's "Quality" filter
    /// chips send. We compare against `probe.width` since aspect
    /// ratios vary and height alone undercounts widescreen content.
    /// Items without width data drop when any of these are active.
    /// Casing is handled by the `CiQuery` extractor (it snake-cases every
    /// incoming key, so `Is4K` / `is4K` both bind `is_4k`).
    #[serde(default)]
    is_4k: Option<bool>,
    #[serde(default)]
    is_hd: Option<bool>,
    #[serde(default)]
    is_3d: Option<bool>,
    /// Pharos extension, not in Jellyfin: `IsReadable=true` leaves out books
    /// no client can open (a DRM-locked Kindle file, or one too damaged to
    /// convert), `false` keeps only those, absent keeps all (B1470). The
    /// Kobo app hides them this way; jellyfin-web never sends it.
    #[serde(default)]
    is_readable: Option<bool>,
    /// Explicit min/max bounds on the source video width. Lets a
    /// power user pick a 1440p cutoff that the canned chips miss.
    #[serde(default)]
    min_width: Option<u32>,
    #[serde(default)]
    max_width: Option<u32>,
    /// Comma-separated synth MusicArtist ids — albums whose ALBUM ARTIST
    /// is one of these. jellyfin-web's album detail "More From {artist}"
    /// section sends this with `IncludeItemTypes=MusicAlbum`.
    #[serde(default)]
    album_artist_ids: Option<String>,
    /// Comma-separated synth MusicArtist ids — albums where the artist
    /// APPEARS (a track's `artist` matches) but is NOT the album artist.
    /// jellyfin-web's artist detail "Appears On" section.
    #[serde(default)]
    contributing_artist_ids: Option<String>,
    /// Comma-separated synth MusicArtist ids — either role matches.
    #[serde(default)]
    artist_ids: Option<String>,
    /// Comma-separated wire ids dropped from the result (jellyfin-web
    /// excludes the page's own item from its "More From" rail).
    #[serde(default)]
    exclude_item_ids: Option<String>,
}

impl ListQuery {
    /// The page size as a `usize` for in-memory windowing (`.take(..)`), with
    /// an absent `Limit` meaning "take everything" (`usize::MAX`) — the
    /// show-all semantics jellyfin-web relies on when its page size is 0.
    fn take_limit(&self) -> usize {
        self.limit.map_or(usize::MAX, |l| l as usize)
    }
}

impl From<&ListQuery> for ItemQuery {
    fn from(q: &ListQuery) -> Self {
        Self {
            start_index: q.start_index,
            limit: q.limit,
            search_term: q.search_term.clone(),
            kinds: parse_kind_filter(q.include_item_types.as_deref()),
            sort_by: q.sort_by.clone(),
            sort_order: q.sort_order.clone(),
            filters: q.filters.clone(),
            ids: q.ids.clone(),
            sort_seed: q.sort_seed,
            genres: q.genres.clone(),
            genre: None,
            tags: q.tags.clone(),
            name_starts_with: q.name_starts_with.clone(),
            name_starts_with_or_greater: q.name_starts_with_or_greater.clone(),
            name_less_than: q.name_less_than.clone(),
            exclude_item_types: q.exclude_item_types.clone(),
            media_types: q.media_types.clone(),
            is_favorite: q.is_favorite,
            is_played: q.is_played,
            min_index_number: q.min_index_number,
            max_index_number: q.max_index_number,
            has_subtitles: q.has_subtitles,
            audio_languages: q.audio_languages.clone(),
            subtitle_languages: q.subtitle_languages.clone(),
            is_4k: q.is_4k,
            is_hd: q.is_hd,
            is_3d: q.is_3d,
            book_readable: q.is_readable,
            min_width: q.min_width,
            max_width: q.max_width,
            collapse_collections: false,
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct UserDataFilter {
    is_favorite: Option<bool>,
    is_played: Option<bool>,
    is_resumable: bool,
}

impl UserDataFilter {
    fn parse(raw: &str) -> Self {
        let mut f = Self::default();
        for tok in raw.split(',').map(str::trim) {
            match tok {
                "IsFavorite" => f.is_favorite = Some(true),
                "IsNotFavorite" => f.is_favorite = Some(false),
                "IsPlayed" => f.is_played = Some(true),
                "IsUnplayed" => f.is_played = Some(false),
                "IsResumable" => f.is_resumable = true,
                _ => {}
            }
        }
        f
    }

    fn is_active(&self) -> bool {
        self.is_favorite.is_some() || self.is_played.is_some() || self.is_resumable
    }

    fn matches(&self, ud: pharos_core::UserItemData) -> bool {
        if let Some(want) = self.is_favorite {
            if ud.is_favorite != want {
                return false;
            }
        }
        if let Some(want) = self.is_played {
            if ud.played != want {
                return false;
            }
        }
        if self.is_resumable && (ud.played || ud.last_played_position_ticks == 0) {
            return false;
        }
        true
    }
}

fn default_limit() -> u32 {
    100
}

/// True when `/Items` asks ONLY for `t`, with no other kind alongside. Those
/// requests short-circuit before the media_items set is read:
/// - `BoxSet` (LIB-C5): box sets live in the `collections` entity table.
/// - `Playlist` (T70): playlists live in the `playlists` entity table.
/// - `MusicAlbum`: pharos stores no album entity (albums are grouped from
///   audio rows). Without the short-circuit the type filter silently
///   dropped nothing and the request returned every kind (jellyfin-web's
///   "More From {artist}" rail rendered TV shows and movies).
fn only_type(q: &ListQuery, t: ItemType) -> bool {
    q.include_item_types
        .as_deref()
        .is_some_and(|types| ItemType::list_is_only(types, &[t]))
}

/// Build the box-set `/Items` page (entity-backed) for a BoxSet-only
/// request, honouring StartIndex / Limit. Shared by `/Items` and
/// `/Users/{u}/Items`.
async fn list_boxsets_page(
    state: &web::Data<AppState>,
    user: &pharos_core::User,
    q: &ListQuery,
) -> Result<serde_json::Value, actix_web::Error> {
    let all: Vec<serde_json::Value> = visible_collections(state, user)
        .await?
        .iter()
        .map(|(cc, count)| collection_dto(state, &cc.collection, *count))
        .collect();
    let total = all.len() as u32;
    let start = q.start_index as usize;
    let page: Vec<serde_json::Value> = all.into_iter().skip(start).take(q.take_limit()).collect();
    Ok(
        serde_json::to_value(pharos_jellyfin_api::dto::ItemsResultDto {
            items: page,
            total_record_count: total,
            start_index: q.start_index,
        })
        .unwrap_or(serde_json::Value::Null),
    )
}

/// Build the playlist `/Items` page (entity-backed) for a Playlist-only
/// request, scoped to the bearer (server-owned playlists always included),
/// honouring StartIndex / Limit. Shared by `/Items` and `/Users/{u}/Items`.
async fn list_playlists_page(
    state: &AppState,
    user: &pharos_core::User,
    q: &ListQuery,
) -> Result<serde_json::Value, actix_web::Error> {
    use pharos_core::PlaylistStore;
    let owner = user.id.0.simple().to_string();
    let rows = state
        .stores
        .playlists_for_owner(Some(&owner))
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let mut all: Vec<serde_json::Value> = Vec::with_capacity(rows.len());
    for pl in &rows {
        let count =
            crate::api::jellyfin::playlists::visible_entry_count(state, user, &pl.wire_id).await?;
        all.push(crate::api::jellyfin::playlists::playlist_dto(
            state, pl, count,
        ));
    }
    let total = all.len() as u32;
    let start = q.start_index as usize;
    let page: Vec<serde_json::Value> = all.into_iter().skip(start).take(q.take_limit()).collect();
    Ok(
        serde_json::to_value(pharos_jellyfin_api::dto::ItemsResultDto {
            items: page,
            total_record_count: total,
            start_index: q.start_index,
        })
        .unwrap_or(serde_json::Value::Null),
    )
}

/// Parse a comma-separated synth-id list into a set for hash matching.
/// B92 — canonicalise each element (the kotlin SDK dashes every id) so a
/// dashed `?ArtistIds=`/`AlbumArtistIds=`/`ContributingArtistIds=`/
/// `ExcludeItemIds=`/`ExcludeArtistIds=` still matches the dashless
/// `artist_id_for`/`album_id_for` hash; dashless ids pass through unchanged.
fn id_set(raw: Option<&str>) -> std::collections::HashSet<String> {
    raw.map(|r| {
        r.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| canonical_wire_id(s).to_ascii_lowercase())
            .collect()
    })
    .unwrap_or_default()
}

/// One synthesised album: grouped audio rows sharing an `album` tag.
struct AlbumAgg {
    name: String,
    album_artist: Option<String>,
    /// Earliest release-year tag across the album's tracks.
    year: Option<u32>,
    child_count: u32,
    /// Earliest track `premiere_date` (Unix seconds).
    premiere_date: Option<i64>,
    /// Newest track `created_at`, so a freshly added track surfaces its album.
    created_at: Option<i64>,
    runtime_ms: u64,
    /// Whether any of its tracks is an audiobook's (ADR-0132), the rule the
    /// album's detail uses too.
    audiobook: bool,
    /// An audiobook's track descriptions with how many tracks carry each
    /// (B1441). Music albums leave it empty.
    overview_votes: Vec<(String, u32)>,
}

impl AlbumAgg {
    /// The description most of an audiobook's tracks carry, as plain text;
    /// a tie goes to the longer text. `None` for music.
    fn overview(&self) -> Option<String> {
        if !self.audiobook {
            return None;
        }
        self.overview_votes
            .iter()
            .max_by_key(|(text, n)| (*n, text.len()))
            .and_then(|(text, _)| pharos_scanner::book::description::clean_description(text))
            .and_then(|(text, _)| text)
    }

    fn vote_overview(&mut self, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        match self.overview_votes.iter_mut().find(|(t, _)| t == text) {
            Some((_, n)) => *n += 1,
            None => self.overview_votes.push((text.to_owned(), 1)),
        }
    }

    fn supports(key: pharos_core::SortKey) -> bool {
        use pharos_core::SortKey;
        matches!(
            key,
            SortKey::Name
                | SortKey::SortName
                | SortKey::AlbumArtist
                | SortKey::PremiereDate
                | SortKey::ProductionYear
                | SortKey::DateCreated
                | SortKey::Runtime
        )
    }

    fn value(&self, key: pharos_core::SortKey) -> SortVal {
        use pharos_core::SortKey;
        match key {
            SortKey::Name => SortVal::Text(self.name.to_lowercase()),
            SortKey::SortName => SortVal::Text(pharos_core::sort_name(&self.name)),
            SortKey::AlbumArtist => self
                .album_artist
                .as_deref()
                .map_or(SortVal::Missing, |a| SortVal::Text(a.to_lowercase())),
            // Tracks without a premiere date still carry a release-year tag.
            SortKey::PremiereDate => SortVal::opt_int(self.premiere_date.or_else(|| {
                self.year
                    .and_then(|y| i32::try_from(y).ok())
                    .map(year_start_epoch)
            })),
            SortKey::ProductionYear => SortVal::opt_int(self.year.map(i64::from)),
            SortKey::DateCreated => SortVal::opt_int(self.created_at),
            SortKey::Runtime => SortVal::Int(i64::try_from(self.runtime_ms).unwrap_or(i64::MAX)),
            _ => SortVal::Missing,
        }
    }
}

/// Group audio rows into albums. `keep` decides which TRACKS participate
/// (artist-role filters); an album aggregates only its kept tracks, and is
/// an audiobook when `is_book` holds for any of them.
fn aggregate_albums<'a>(
    items: impl IntoIterator<Item = &'a MediaItem>,
    keep: impl Fn(&MediaItem) -> bool,
    is_book: impl Fn(&MediaItem) -> bool,
) -> Vec<AlbumAgg> {
    use std::collections::HashMap;
    let mut map: HashMap<String, AlbumAgg> = HashMap::new();
    for i in items {
        if i.kind != pharos_core::MediaKind::Audio || !keep(i) {
            continue;
        }
        let Some(name) = i.probe.album.as_deref().filter(|a| !a.is_empty()) else {
            continue;
        };
        let e = map.entry(name.to_string()).or_insert_with(|| AlbumAgg {
            name: name.to_string(),
            album_artist: None,
            year: None,
            child_count: 0,
            premiere_date: None,
            created_at: None,
            runtime_ms: 0,
            audiobook: false,
            overview_votes: Vec::new(),
        });
        e.child_count += 1;
        if is_book(i) {
            e.audiobook = true;
            if let Some(text) = i.metadata.overview.as_deref() {
                e.vote_overview(text);
            }
        }
        e.premiere_date = match (e.premiere_date, i.metadata.premiere_date) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        e.created_at = e.created_at.max(i.created_at);
        e.runtime_ms = e
            .runtime_ms
            .saturating_add(i.probe.duration_ms.unwrap_or(0));
        if e.album_artist.is_none() {
            e.album_artist = i
                .probe
                .album_artist
                .clone()
                .or_else(|| i.probe.artist.clone());
        }
        e.year = match (e.year, i.probe.year) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }
    map.into_values().collect()
}

/// Wire DTO for one synthesised album (matches the `/Albums` shape, plus
/// the year + child count the detail rails render).
///
/// B149: the Primary tag comes from `synth_primary_tag`, i.e. the SAME lookup
/// that serves the image, so a tag is advertised only when there are bytes
/// behind it. It used to be a hash of the album id, emitted unconditionally —
/// which told every client to fetch a cover for albums that had none and
/// produced a burst of `coil3.network.HttpException: HTTP 404` on the Google TV
/// app for each screen of tiles. Advertising art that cannot be served is the
/// mirror of B130 (art that could be served but was never advertised), and it
/// is worse: the client pays for the request and still shows a blank.
async fn synth_album_dto(state: &AppState, a: &AlbumAgg) -> serde_json::Value {
    use crate::api::jellyfin::dto::{album_id_for, artist_id_for};
    let album_id = album_id_for(&a.name);
    let image_tags = crate::api::jellyfin::images::synth_primary_tag(state, &album_id).await;
    // B78/V38 — typed SynthItemDto, serialized to keep the Value return.
    let mut dto = serde_json::to_value(SynthItemDto {
        child_count: Some(a.child_count),
        production_year: a.year.map(|y| y as i32),
        album_artist: a.album_artist.clone(),
        // `Artists` (strings) as well as `AlbumArtists` (NameGuidPair):
        // see SynthItemDto::artists for why the client needs both.
        artists: a
            .album_artist
            .as_deref()
            .map(|artist| vec![artist.to_string()]),
        album_artists: a.album_artist.as_deref().map(|artist| {
            vec![NameGuidPairDto {
                name: artist.to_string(),
                id: artist_id_for(artist),
            }]
        }),
        image_tags,
        backdrop_image_tags: Some(Vec::new()),
        genres: Some(Vec::new()),
        tags: Some(Vec::new()),
        overview: a.overview(),
        ..SynthItemDto::folder(
            album_id,
            a.name.clone(),
            state.server_id.clone(),
            ItemType::MusicAlbum.as_wire(),
        )
    })
    .unwrap_or(serde_json::Value::Null);
    mark_album(&mut dto, a.runtime_ms, a.audiobook);
    dto
}

/// An album DTO's length and, when it is an audiobook (ADR-0132), the
/// Pharos-only `PharosAudiobook` mark the native API reads.
fn mark_album(dto: &mut serde_json::Value, runtime_ms: u64, audiobook: bool) {
    let Some(obj) = dto.as_object_mut() else {
        return;
    };
    obj.insert(
        "RunTimeTicks".into(),
        serde_json::Value::from(runtime_ms.saturating_mul(10_000)),
    );
    if audiobook {
        obj.insert("PharosAudiobook".into(), serde_json::Value::Bool(true));
    }
}

/// The tiles a latest rail shows for `folds`, each several newly added
/// episodes of one show or tracks of one album (spec 038 FR-106): the series
/// or album DTO, dated by its newest child, with `ChildCount` the number of
/// new children, as Jellyfin's grouped Latest reports it. The series'
/// metadata is read in one query. `None` for a fold that is neither.
pub(crate) async fn latest_group_dtos(
    state: &AppState,
    user_id: UserId,
    folds: &[Vec<&MediaItem>],
) -> Result<Vec<Option<serde_json::Value>>, pharos_core::DomainError> {
    use pharos_core::SeriesMetadataStore;
    use std::collections::HashSet;
    let keys: Vec<String> = folds
        .iter()
        .filter_map(|f| f.first())
        .filter(|c| c.kind == MediaKind::Episode)
        .filter_map(|c| c.series.as_ref().map(|s| s.series_key().to_string()))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let mut meta = if keys.is_empty() {
        Default::default()
    } else {
        state.stores.series_metadata_by_keys(&keys).await?
    };
    crate::services::metadata_text::localize_series(state, user_id, &mut meta).await;
    let mut out = Vec::with_capacity(folds.len());
    for children in folds {
        let Some(first) = children.first() else {
            out.push(None);
            continue;
        };
        let count = u32::try_from(children.len()).unwrap_or(u32::MAX);
        let dto = match (first.kind, first.series.as_ref()) {
            (MediaKind::Episode, Some(series)) => {
                let mut dto = series_dto(
                    &state.server_id,
                    series,
                    count,
                    count,
                    meta.get(series.series_key()),
                    library_parent_id(state, first),
                );
                // Only the new episodes were read, so the show's own totals
                // are not known here; ChildCount is the new ones.
                if let Some(map) = dto.as_object_mut() {
                    map.remove("RecursiveItemCount");
                }
                Some(dto)
            }
            (MediaKind::Audio, _) => match aggregate_albums(
                children.iter().copied(),
                |_| true,
                |i| state.is_audiobook(i),
            )
            .into_iter()
            .next()
            {
                Some(album) => Some(synth_album_dto(state, &album).await),
                None => None,
            },
            _ => None,
        };
        out.push(dto.map(|mut dto| {
            if let Some(at) = children.iter().filter_map(|c| c.created_at).max() {
                dto["DateCreated"] =
                    serde_json::Value::String(crate::api::jellyfin::dto::format_iso8601(at));
            }
            dto
        }));
    }
    Ok(out)
}

/// Sort synthesised albums per the request: each `SortBy` key an album has
/// data for (name, artist, premiere date, year, date added, runtime) takes its
/// own `SortOrder` token, as in `sort_chain`; with none of those the order is
/// by name. The music rails ask for `PremiereDate,ProductionYear,SortName`.
fn sort_album_aggs(aggs: &mut [AlbumAgg], sort_by: Option<&str>, orders: &[bool]) {
    let chain: Vec<_> = sort_by
        .map(|raw| sort_chain(raw, orders, false))
        .unwrap_or_default()
        .into_iter()
        .filter(|(key, _)| AlbumAgg::supports(*key))
        .collect();
    let by_name = |a: &AlbumAgg, b: &AlbumAgg| a.name.to_lowercase().cmp(&b.name.to_lowercase());
    if chain.is_empty() {
        if sort_desc_at(orders, 0) {
            aggs.sort_by(|a, b| by_name(b, a));
        } else {
            aggs.sort_by(by_name);
        }
    } else {
        // `aggs` comes from a HashMap, so name is the deterministic tiebreak.
        aggs.sort_by(|a, b| {
            compare_by_chain(a, b, &chain, AlbumAgg::value).then_with(|| by_name(a, b))
        });
    }
}

/// Whether audio row `i` is filed under `artist` on an artist page: its
/// album artist, or its track artist when it has no (or an empty) album
/// artist.
pub(crate) fn on_artist_page(i: &MediaItem, artist: &str) -> bool {
    filed_artist(i).is_some_and(|a| a.eq_ignore_ascii_case(artist))
}

pub(crate) fn filed_artist(i: &MediaItem) -> Option<&str> {
    i.probe
        .album_artist
        .as_deref()
        .filter(|a| !a.is_empty())
        .or(i.probe.artist.as_deref())
}

/// The albums the kept audio rows of `items` make up, sorted per the
/// request, as DTOs.
async fn album_dtos(
    state: &AppState,
    items: &[MediaItem],
    keep: impl Fn(&MediaItem) -> bool,
    sort_by: Option<&str>,
    orders: &[bool],
) -> Vec<serde_json::Value> {
    let mut aggs = aggregate_albums(items, keep, |i| state.is_audiobook(i));
    sort_album_aggs(&mut aggs, sort_by, orders);
    let mut dtos = Vec::with_capacity(aggs.len());
    for a in &aggs {
        dtos.push(synth_album_dto(state, a).await);
    }
    dtos
}

/// The artists the audio rows of `items` are filed under (see
/// [`on_artist_page`]), in name order. Names differing only in case are one
/// artist, as the artist page matches them so, listed under the first
/// spelling in sort order. Every artist listed has a track on its page.
fn filed_artist_names(items: &[MediaItem]) -> Vec<&str> {
    let mut names: Vec<&str> = items
        .iter()
        .filter(|i| i.kind == MediaKind::Audio)
        .filter_map(filed_artist)
        .filter(|n| !n.is_empty())
        .collect();
    names.sort_by_cached_key(|n| (n.to_lowercase(), n.to_string()));
    names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    names
}

/// The folder DTOs for artists `names`, with their image tags.
async fn artist_dtos(state: &AppState, names: &[&str]) -> Vec<serde_json::Value> {
    let mut dtos: Vec<SynthItemDto> = names.iter().map(|n| artist_folder(state, n)).collect();
    crate::api::jellyfin::images::stamp_synth_image_tags(state, &mut dtos).await;
    dtos.into_iter()
        .map(|d| serde_json::to_value(d).unwrap_or(serde_json::Value::Null))
        .collect()
}

/// The folder DTO for artist `name`, as `/Artists` lists it.
fn artist_folder(state: &AppState, name: &str) -> SynthItemDto {
    use crate::api::jellyfin::dto::artist_id_for;
    SynthItemDto {
        image_tags: Some(Default::default()),
        backdrop_image_tags: Some(Vec::new()),
        genres: Some(Vec::new()),
        tags: Some(Vec::new()),
        ..SynthItemDto::folder(
            artist_id_for(name),
            name.to_owned(),
            state.server_id.clone(),
            ItemType::MusicArtist.as_wire(),
        )
    }
}

/// Music short-circuits for `/Items` + `/Users/{u}/Items`. Returns `None`
/// when the request isn't a music-shaped one (the caller continues down
/// the SQL list path).
///
/// Handles:
/// - `IncludeItemTypes=MusicAlbum` (+ AlbumArtistIds / ContributingArtistIds /
///   ArtistIds / ExcludeItemIds) — the album grid, the "More From {artist}"
///   rail (album detail) and "Appears On" (artist detail).
/// - `ParentId=<artist synth id>` with no explicit type filter — the artist
///   detail's discography: the artist's ALBUMS (jellyfin-web renders this
///   section as album cards; raw tracks left it effectively empty), plus any
///   loose tracks that have no album tag.
async fn maybe_list_music(
    state: &AppState,
    user: &pharos_core::User,
    q: &ListQuery,
) -> Result<Option<HttpResponse>, actix_web::Error> {
    use crate::api::jellyfin::dto::{album_id_for, artist_id_for};

    let album_only = only_type(q, ItemType::MusicAlbum);
    // Artist-children shape: ParentId resolves to an artist, no type filter.
    let artist_parent: Option<String> = if q.include_item_types.is_none() {
        match resolve_parent_filter(state, q.parent_id.as_deref())
            .await
            .map_err(|e| error::ErrorInternalServerError(e.to_string()))?
        {
            ParentResolution::Filter(pharos_core::ParentFilter::Artist { name }) => Some(name),
            _ => None,
        }
    } else {
        None
    };
    if !album_only && artist_parent.is_none() {
        return Ok(None);
    }

    let all = state
        .list_items_cached()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let all = crate::services::access::visible_items(state, user, all, "music")
        .await
        .map_err(crate::api::jellyfin::access_error)?;
    let orders = parse_sort_orders(q.sort_order.as_deref());

    if let Some(artist) = artist_parent {
        // Discography: albums whose album artist is this artist, falling
        // back to the track `artist` for untagged album_artist rows.
        let mut items = album_dtos(
            state,
            &all,
            |i| on_artist_page(i, &artist),
            q.sort_by.as_deref(),
            &orders,
        )
        .await;
        // Loose tracks (no album tag) still belong on the artist page.
        let loose: Vec<&MediaItem> = all
            .iter()
            .filter(|i| {
                i.kind == pharos_core::MediaKind::Audio
                    && i.probe.album.as_deref().unwrap_or("").is_empty()
                    && [i.probe.artist.as_deref(), i.probe.album_artist.as_deref()]
                        .into_iter()
                        .flatten()
                        .any(|a| a.eq_ignore_ascii_case(&artist))
            })
            .collect();
        if !loose.is_empty() {
            let ids: Vec<u64> = loose.iter().map(|i| i.id).collect();
            let ud = state
                .stores
                .user_data_bulk(user.id, &ids)
                .await
                .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
            for (n, t) in loose.iter().enumerate() {
                let d = ud.get(n).copied().unwrap_or_default();
                items.push(
                    serde_json::to_value(
                        BaseItemDto::from_domain_with_user_data(t, &state.server_id, d)
                            .with_converted_book(
                                crate::book_convert::converted_book_path(state.books.as_ref(), t)
                                    .as_deref(),
                            ),
                    )
                    .unwrap_or_default(),
                );
            }
        }
        let total = items.len() as u32;
        let start = q.start_index as usize;
        let page: Vec<serde_json::Value> =
            items.into_iter().skip(start).take(q.take_limit()).collect();
        return Ok(Some(crate::api::jellyfin::wire::query_result(
            page,
            total,
            q.start_index,
        )));
    }

    // Album-only listing. Artist-role filters (synth-id sets — recovered by
    // hashing each track's artist names, same one-way scheme as ParentId).
    let album_artist_ids = id_set(q.album_artist_ids.as_deref());
    let contributing_ids = id_set(q.contributing_artist_ids.as_deref());
    let any_artist_ids = id_set(q.artist_ids.as_deref());
    let exclude_ids = id_set(q.exclude_item_ids.as_deref());
    // V1588 — `searchTerm` on the album grid (the Kobo's Music and
    // Audiobooks search): every word of it is in the album's name, its album
    // artist or its artist, in any order, as the SQL path matches a title.
    let search_words: Vec<String> = q
        .search_term
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|t| {
            let words = pharos_core::search_tokens(t);
            if words.is_empty() || words.len() > pharos_core::fuzzy::MAX_WORDS {
                vec![t.to_lowercase()]
            } else {
                words
            }
        })
        .unwrap_or_default();
    let track_matches = |i: &MediaItem| -> bool {
        let fields: Vec<String> = [
            i.probe.album.as_deref(),
            i.probe.album_artist.as_deref(),
            i.probe.artist.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::to_lowercase)
        .collect();
        search_words
            .iter()
            .all(|w| fields.iter().any(|f| f.contains(w.as_str())))
    };
    let keep = |i: &MediaItem| -> bool {
        let aa_hash = i
            .probe
            .album_artist
            .as_deref()
            .map(|a| artist_id_for(a).to_ascii_lowercase());
        let ar_hash = i
            .probe
            .artist
            .as_deref()
            .map(|a| artist_id_for(a).to_ascii_lowercase());
        if !album_artist_ids.is_empty()
            && !aa_hash
                .as_deref()
                .is_some_and(|h| album_artist_ids.contains(h))
        {
            return false;
        }
        if !contributing_ids.is_empty() {
            // Appears On: performs on the track but is not the album artist.
            let contributes = ar_hash
                .as_deref()
                .is_some_and(|h| contributing_ids.contains(h));
            let owns_album = aa_hash
                .as_deref()
                .is_some_and(|h| contributing_ids.contains(h));
            if !contributes || owns_album {
                return false;
            }
        }
        if !any_artist_ids.is_empty()
            && !aa_hash
                .as_deref()
                .is_some_and(|h| any_artist_ids.contains(h))
            && !ar_hash
                .as_deref()
                .is_some_and(|h| any_artist_ids.contains(h))
        {
            return false;
        }
        true
    };
    // B1454 — a library ParentId scopes the albums to the tracks that library
    // owns, so a Books library lists its audiobooks rather than every album.
    let (scope, library) = album_library_scope(state, q.parent_id.as_deref());
    scope.record();
    let in_scope = |i: &MediaItem| match library.as_deref() {
        Some(wire_id) => library_parent_id(state, i).as_deref() == Some(wire_id),
        None => true,
    };
    // A match on one track keeps its whole album, so the tile's counts and
    // length are the album's, not the matching tracks'. Only a track the
    // listing would show counts as a match: one in another library, or by an
    // artist the filters leave out, must not bring in a listed album that
    // merely shares its album name. Nor does an item that is not a track
    // (a music video or a film carrying an album tag): the listing only
    // ever lists audio.
    let found_albums: Option<std::collections::HashSet<&str>> =
        (!search_words.is_empty()).then(|| {
            all.iter()
                .filter(|i| {
                    i.kind == MediaKind::Audio && in_scope(i) && keep(i) && track_matches(i)
                })
                .filter_map(|i| i.probe.album.as_deref())
                .collect()
        });
    let searched = |i: &MediaItem| -> bool {
        found_albums.as_ref().is_none_or(|found| {
            i.probe
                .album
                .as_deref()
                .is_some_and(|album| found.contains(album))
        })
    };
    let mut aggs = aggregate_albums(
        all.iter(),
        |i| in_scope(i) && keep(i) && searched(i),
        |i| state.is_audiobook(i),
    );
    tracing::debug!(
        parent_id = q.parent_id.as_deref().unwrap_or(""),
        scope = scope.label(),
        library = library.as_deref().unwrap_or(""),
        albums = aggs.len(),
        "album listing scope"
    );
    if !exclude_ids.is_empty() {
        aggs.retain(|a| !exclude_ids.contains(&album_id_for(&a.name).to_ascii_lowercase()));
    }
    sort_album_aggs(&mut aggs, q.sort_by.as_deref(), &orders);
    let total = aggs.len() as u32;
    let start = q.start_index as usize;
    let mut page: Vec<serde_json::Value> = Vec::new();
    for a in aggs.iter().skip(start).take(q.take_limit()) {
        page.push(synth_album_dto(state, a).await);
    }
    Ok(Some(crate::api::jellyfin::wire::query_result(
        page,
        total,
        q.start_index,
    )))
}

/// B1454 / V1440 — how an album-only listing's `ParentId` scopes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AlbumScope {
    /// No `ParentId`: every album the user can see.
    All,
    /// `ParentId` names a library: only albums whose tracks it owns.
    Library,
    /// `ParentId` names something else, which this listing does not scope by.
    NotALibrary,
}

impl AlbumScope {
    #[cfg(test)]
    pub(crate) const ALL: [Self; 3] = [Self::All, Self::Library, Self::NotALibrary];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Library => "library",
            Self::NotALibrary => "not_a_library",
        }
    }

    fn record(self) {
        metrics::counter!("pharos_album_list_scope_total", "scope" => self.label()).increment(1);
    }
}

/// The scope of an album listing under `parent_id`, and the wire id of the
/// library it names. A typed library or a bare media root both count, matched
/// the way [`library_parent_id`] names an item's library.
pub(crate) fn album_library_scope(
    state: &AppState,
    parent_id: Option<&str>,
) -> (AlbumScope, Option<String>) {
    let Some(raw) = parent_id else {
        return (AlbumScope::All, None);
    };
    let canonical = canonical_wire_id(raw);
    let pid: &str = canonical.as_ref();
    if pid.is_empty() || pid == "00000000000000000000000000000000" {
        return (AlbumScope::All, None);
    }
    let named = state.libraries().iter().any(|l| l.wire_id == pid)
        || state
            .media_roots
            .iter()
            .any(|r| library_id_for_root(r) == pid);
    if named {
        (AlbumScope::Library, Some(pid.to_owned()))
    } else {
        (AlbumScope::NotALibrary, None)
    }
}

async fn list_items(
    state: web::Data<AppState>,
    user: AuthUser,
    q: CiQuery<ListQuery>,
) -> Result<impl Responder, actix_web::Error> {
    // LIB-C5 — BoxSet-only listing comes from the collections entity table.
    if only_type(&q, ItemType::BoxSet) {
        return Ok(crate::api::jellyfin::wire::json(
            &list_boxsets_page(&state, &user.0, &q).await?,
        ));
    }
    // T70 — Playlist-only listing comes from the playlists entity table.
    if only_type(&q, ItemType::Playlist) {
        return Ok(crate::api::jellyfin::wire::json(
            &list_playlists_page(&state, &user.0, &q).await?,
        ));
    }
    if let Some(resp) = maybe_list_music(&state, &user.0, &q).await? {
        return Ok(resp);
    }
    if let Some(resp) = maybe_list_virtual_shows(&state, user.0.id, &user.0.policy, &q).await? {
        return Ok(resp);
    }
    let dto = run_items_list(&state, &user.0, &q).await?;
    Ok(crate::api::jellyfin::wire::json(&dto))
}

async fn list_user_items(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
    q: CiQuery<ListQuery>,
) -> Result<impl Responder, actix_web::Error> {
    // V9 spirit: the path user must match the bearer. Reject mismatched.
    let user_path = path.into_inner();
    let bearer_id = user.0.id.0.simple().to_string();
    if user_path != bearer_id {
        return Err(error::ErrorForbidden("user mismatch"));
    }
    // LIB-C5 — BoxSet-only listing comes from the collections entity table.
    if only_type(&q, ItemType::BoxSet) {
        return Ok(crate::api::jellyfin::wire::json(
            &list_boxsets_page(&state, &user.0, &q).await?,
        ));
    }
    // T70 — Playlist-only listing comes from the playlists entity table.
    if only_type(&q, ItemType::Playlist) {
        return Ok(crate::api::jellyfin::wire::json(
            &list_playlists_page(&state, &user.0, &q).await?,
        ));
    }
    if let Some(resp) = maybe_list_music(&state, &user.0, &q).await? {
        return Ok(resp);
    }
    // Virtual Series/Season listing — pharos stores no Series/Season row, so a
    // `IncludeItemTypes=Series` (or `Season`) browse collapses the scoped
    // episodes into synthetic folder tiles. jellyfin-web's TV-library grid and
    // its "Shows" view both issue this; without the collapse they'd render one
    // tile per episode instead of one per show, so a series like Show U
    // never appears as a browsable entry.
    if let Some(resp) = maybe_list_virtual_shows(&state, user.0.id, &user.0.policy, &q).await? {
        return Ok(resp);
    }
    let dto = run_items_list(&state, &user.0, &q).await?;
    Ok(crate::api::jellyfin::wire::json(&dto))
}

/// `/Items` and `/Users/{u}/Items` for stored items: the listing comes
/// from [`crate::services::library::query`], shared with the native
/// `Library.query`; this only encodes it.
async fn run_items_list(
    state: &AppState,
    user: &pharos_core::User,
    q: &ListQuery,
) -> Result<ItemsResultDto, actix_web::Error> {
    let page = crate::services::library::query(state, user, q.parent_id.as_deref(), &q.into())
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    build_items_page_with_fields(
        state,
        user.id,
        &page.items,
        page.total,
        page.start,
        q.fields.as_deref(),
    )
    .await
}

/// How a `?ParentId=` resolved against the store / config.
pub(crate) enum ParentResolution {
    /// No parent restriction (absent / zero-guid placeholder).
    All,
    /// A typed [`pharos_core::ParentFilter`] for the SQL query.
    Filter(pharos_core::ParentFilter),
    /// A configured media root WITHOUT a typed-library entity row — scope by
    /// component-boundary path prefix (test-only `with_media_roots` path).
    PathPrefix(String),
    /// LIB-C4 legacy fallback: the genre synth id matched no `item_genres`
    /// row (un-backfilled), but a `probe.genre` token hashes to it. Scope by
    /// the legacy probe-column genre name.
    GenreProbe(String),
    /// The id matched no known entity / synth key — render an empty library.
    Empty,
}

/// Canonicalise a client-supplied wire id (`ParentId`, a `/Items/{id}` or
/// `/Shows/{id}` path segment, a `SeasonId`, …) to pharos's stored form.
///
/// pharos emits every id in the dashless 32-hex shape [`library_id_for_root`]
/// and the synth-id hashers produce. jellyfin-web echoes that shape back
/// verbatim, but jellyfin-sdk-kotlin (Android TV) round-trips every id through
/// a `Uuid` type and re-serialises it dashed
/// (`6dcaebce-be81-6e0b-6dca-ebcebe816e0b`). Real ids are handled by
/// [`parse_item_id`](pharos_jellyfin_api::dto::parse_item_id) (dashed-aware),
/// but SYNTH ids (library / series / season / genre / collection …) are
/// resolved by comparing the raw path/query string to the dashless
/// `*_id_for_key` hash, so a dashed synth id matches nothing: the browse falls
/// to `Empty` (B82) or a show won't open its season list / "Go to Series"
/// dead-ends (B85). Strip the dashes of a canonical 8-4-4-4-12 hex UUID and
/// lowercase; leave every other shape (dashless hex, legacy decimal, non-id
/// garbage) untouched so no other branch changes behaviour.
pub(crate) fn canonical_wire_id(pid: &str) -> std::borrow::Cow<'_, str> {
    let b = pid.as_bytes();
    let dashed_uuid = b.len() == 36
        && b[8] == b'-'
        && b[13] == b'-'
        && b[18] == b'-'
        && b[23] == b'-'
        && pid
            .bytes()
            .enumerate()
            .all(|(i, c)| matches!(i, 8 | 13 | 18 | 23) || c.is_ascii_hexdigit());
    if dashed_uuid {
        std::borrow::Cow::Owned(
            pid.chars()
                .filter(|&c| c != '-')
                .map(|c| c.to_ascii_lowercase())
                .collect(),
        )
    } else {
        std::borrow::Cow::Borrowed(pid)
    }
}

/// How long a [`SynthParents`] memo answers "no such synth id" before a miss
/// rebuilds it. The library generation only moves on the replica that ran the
/// scan, so a follower relies on this to learn about a show added elsewhere.
const SYNTH_PARENTS_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(60);

/// Every synth series/season/artist/album wire id mapped to the filter it
/// names, built from one pass over the store's distinct keys.
pub(crate) struct SynthParents {
    generation: u64,
    built_at: std::time::Instant,
    filters: std::collections::HashMap<String, pharos_core::ParentFilter>,
}

/// What [`synth_parent_filter`] did, for `pharos_synth_parent_lookup_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SynthParentLookup {
    /// The current memo named the id.
    Hit,
    /// A memo behind the library named the id; a refresh runs in the
    /// background.
    Stale,
    /// The current memo does not know the id: not a synth parent.
    Miss,
    /// The memo was absent, or behind the library or too old for an id it
    /// does not know, so this caller waited for a rebuild.
    Rebuilt,
}

impl SynthParentLookup {
    pub(crate) fn label(self) -> &'static str {
        match self {
            SynthParentLookup::Hit => "hit",
            SynthParentLookup::Stale => "stale",
            SynthParentLookup::Miss => "miss",
            SynthParentLookup::Rebuilt => "rebuilt",
        }
    }
}

/// The parent filter a synth series/season/artist/album wire id names, if any.
///
/// An id the memo knows answers at once. When the library has moved since the
/// memo was built, that answer may be a moment stale, so one background
/// rebuild is started rather than holding every request behind four table
/// scans (B612). An id the memo does not know waits for a current memo: it is
/// most likely the show the library change just added. A genre or person id
/// therefore costs at most one scan a minute or per library change. A show
/// deleted on another replica keeps resolving to its (now empty) filter on
/// this one until the generation moves.
async fn synth_parent_filter(
    state: &AppState,
    pid: &str,
) -> Result<Option<pharos_core::ParentFilter>, pharos_core::DomainError> {
    let generation = || {
        state
            .library_generation
            .load(std::sync::atomic::Ordering::Relaxed)
    };
    let fresh = |m: &SynthParents| {
        m.generation >= generation()
            && (m.filters.contains_key(pid) || m.built_at.elapsed() < SYNTH_PARENTS_MAX_AGE)
    };
    let mut memo = state.synth_parents_memo();
    let mut outcome = SynthParentLookup::Hit;
    if let Some(m) = memo
        .as_deref()
        .filter(|m| !fresh(m) && m.filters.contains_key(pid))
    {
        outcome = SynthParentLookup::Stale;
        let found = m.filters.get(pid).cloned();
        refresh_synth_parents(state);
        metrics::counter!("pharos_synth_parent_lookup_total", "outcome" => outcome.label())
            .increment(1);
        return Ok(found);
    }
    if !memo.as_deref().is_some_and(fresh) {
        let _build = state
            .synth_parents_build
            .lock()
            .instrument(tracing::info_span!("synth_parents.build_wait"))
            .await;
        memo = state.synth_parents_memo();
        if !memo.as_deref().is_some_and(fresh) {
            let built =
                std::sync::Arc::new(build_synth_parents(&state.stores, generation()).await?);
            *state
                .synth_parents
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(built.clone());
            memo = Some(built);
            outcome = SynthParentLookup::Rebuilt;
        }
    }
    let found = memo.as_deref().and_then(|m| m.filters.get(pid).cloned());
    if found.is_none() && outcome == SynthParentLookup::Hit {
        outcome = SynthParentLookup::Miss;
    }
    metrics::counter!("pharos_synth_parent_lookup_total", "outcome" => outcome.label())
        .increment(1);
    Ok(found)
}

/// Rebuild the synth parent memo in the background, unless a build is already
/// running (it will be at least as new).
fn refresh_synth_parents(state: &AppState) {
    let Ok(guard) = state.synth_parents_build.clone().try_lock_owned() else {
        return;
    };
    let stores = state.stores.clone();
    let memo = state.synth_parents.clone();
    let generation = state
        .library_generation
        .load(std::sync::atomic::Ordering::Relaxed);
    let span = tracing::info_span!(parent: None, "synth_parents.refresh", generation);
    span.follows_from(tracing::Span::current());
    tokio::spawn(
        async move {
            let _guard = guard;
            match build_synth_parents(&stores, generation).await {
                Ok(built) => {
                    *memo
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some(std::sync::Arc::new(built));
                }
                Err(e) => tracing::warn!(error = %e, "synth parent memo refresh failed"),
            }
        }
        .instrument(span),
    );
}

/// Hash every distinct series, season, artist and album key. The first kind
/// to claim an id keeps it, in the order the per-request lookup used to try.
/// The four scans run at once.
#[tracing::instrument(skip(stores))]
async fn build_synth_parents(
    stores: &crate::state::Stores,
    generation: u64,
) -> Result<SynthParents, pharos_core::DomainError> {
    use crate::api::jellyfin::dto::{
        album_id_for, artist_id_for, season_id_for_key, series_id_for_key,
    };
    use pharos_core::ParentFilter;
    let (series, seasons, artists, albums) = tokio::try_join!(
        stores.distinct_series_keys(),
        stores.distinct_season_keys(),
        stores.distinct_artist_names(),
        stores.distinct_album_names(),
    )?;
    let mut filters = std::collections::HashMap::new();
    for (folder, name) in series {
        let id = series_id_for_key(folder.as_deref(), &name);
        filters
            .entry(id)
            .or_insert(ParentFilter::Series { folder, name });
    }
    for (folder, name, season) in seasons {
        let Ok(season) = u32::try_from(season) else {
            continue;
        };
        let id = season_id_for_key(folder.as_deref(), &name, season);
        filters.entry(id).or_insert(ParentFilter::Season {
            folder,
            name,
            season,
        });
    }
    for name in artists {
        filters
            .entry(artist_id_for(&name))
            .or_insert(ParentFilter::Artist { name });
    }
    for name in albums {
        filters
            .entry(album_id_for(&name))
            .or_insert(ParentFilter::Album { name });
    }
    tracing::debug!(ids = filters.len(), generation, "synth parent memo built");
    Ok(SynthParents {
        generation,
        built_at: std::time::Instant::now(),
        filters,
    })
}

/// LIB-B2 — resolve a `?ParentId=` to a [`ParentResolution`] WITHOUT loading
/// the item set. Mirrors the branch order of the legacy `restrict_to_parent`:
/// library → series → season → artist → album → genre → person → studio →
/// collection → tag, falling to `Empty` for an unknown id. The synth
/// series/season/artist/album ids are one-way hashes, so the matching
/// folder/name is recovered by hashing the store's distinct candidate keys.
pub(crate) async fn resolve_parent_filter(
    state: &AppState,
    parent_id: Option<&str>,
) -> Result<ParentResolution, pharos_core::DomainError> {
    use pharos_core::{
        CollectionStore, GenreStore, LibraryStore, ParentFilter, PersonStore, StudioStore, TagStore,
    };
    let Some(pid) = parent_id else {
        return Ok(ParentResolution::All);
    };
    // B82 — accept the dashed UUID the kotlin SDK re-emits, not just the
    // dashless form jellyfin-web echoes.
    let canonical = canonical_wire_id(pid);
    let pid: &str = canonical.as_ref();
    if pid.is_empty() || pid == "00000000000000000000000000000000" {
        return Ok(ParentResolution::All);
    }

    // 1) Typed library entity by wire_id. Clone the (wire_id, root) out of the
    // read guard first so it isn't held across the `await` below.
    let matched_lib = state
        .libraries()
        .iter()
        .find(|l| l.wire_id == pid)
        .map(|l| (l.wire_id.clone(), l.root_path.clone()));
    if let Some((wire_id, root_path)) = matched_lib {
        if let Ok(true) = state.stores.library_has_items(&wire_id).await {
            return Ok(ParentResolution::Filter(ParentFilter::Library { wire_id }));
        }
        // No backfilled rows yet → path-prefix fallback against the root.
        return Ok(ParentResolution::PathPrefix(root_path));
    }
    // Legacy media-root (no typed-library entity) → path-prefix scope.
    if let Some(root) = state
        .media_roots
        .iter()
        .find(|r| library_id_for_root(r) == pid)
    {
        return Ok(ParentResolution::PathPrefix(
            root.to_string_lossy().into_owned(),
        ));
    }

    // 2-5) Series / season / artist / album synth ids.
    if let Some(filter) = synth_parent_filter(state, pid).await? {
        return Ok(ParentResolution::Filter(filter));
    }

    // 6-10) Entity wire-id pivots — the wire id IS the filter param, but we
    // probe the join first so an id matching no row falls through to Empty
    // (mirrors the legacy "non-empty ids" guard, except collections which
    // resolve even when empty so a fresh box set browses cleanly).
    if !state.stores.item_ids_for_genre(pid).await?.is_empty() {
        return Ok(ParentResolution::Filter(ParentFilter::Genre {
            wire_id: pid.to_string(),
        }));
    }
    // LIB-C4 legacy fallback: the entity join is empty (rows scanned before
    // C4 + not backfilled), so resolve the genre NAME from the probe column
    // by hashing each distinct `probe.genre` token and scope by it.
    {
        let fields = state.stores.distinct_genre_fields().await?;
        for raw in &fields {
            for token in pharos_core::split_genre_field(raw) {
                if pharos_core::genre_wire_id(&token) == pid {
                    return Ok(ParentResolution::GenreProbe(token));
                }
            }
        }
    }
    if !state.stores.item_ids_for_person(pid).await?.is_empty() {
        return Ok(ParentResolution::Filter(ParentFilter::Person {
            wire_id: pid.to_string(),
        }));
    }
    if !state.stores.item_ids_for_studio(pid).await?.is_empty() {
        return Ok(ParentResolution::Filter(ParentFilter::Studio {
            wire_id: pid.to_string(),
        }));
    }
    // Collection resolves on existence (even when empty) so a freshly-created
    // empty box set browses to an empty list rather than falling to Empty.
    if state.stores.collection_by_wire_id(pid).await?.is_some() {
        return Ok(ParentResolution::Filter(ParentFilter::Collection {
            wire_id: pid.to_string(),
        }));
    }
    if !state.stores.item_ids_for_tag(pid).await?.is_empty() {
        return Ok(ParentResolution::Filter(ParentFilter::Tag {
            wire_id: pid.to_string(),
        }));
    }

    Ok(ParentResolution::Empty)
}

/// The sort key family the legacy `filter_and_sort` recognised. Anything not
/// listed here falls to `SortName` (parity with the in-memory `_` arm).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SortPrimary {
    None,
    Random,
    DateCreated,
    Runtime,
    AlbumArtist,
    Album,
    /// Album track order: disc then track then name. jellyfin-web's album
    /// detail sends `SortBy=ParentIndexNumber,IndexNumber,SortName`.
    TrackOrder,
    /// 004-books — a books library's reading order: series, then volume. The
    /// token `SeriesSortName` is what jellyfin-web sends for a shelf view.
    BookSeriesOrder,
    /// A single metadata or user-data column: `PremiereDate`,
    /// `ProductionYear`, `CommunityRating`, `CriticRating`, `PlayCount` or
    /// `DatePlayed`. Unknown values sort smallest.
    Keyed(pharos_core::SortKey),
    /// `SortBy=Name`: the plain case-folded title (Jellyfin's `CleanName`).
    Name,
    /// `SortBy=SortName`, the default, and any unrecognised token: the stored
    /// sort name (articles dropped, digits padded).
    SortName,
}

/// Map the raw `SortBy` to its [`SortPrimary`], replicating the legacy
/// "first non-empty comma token, else SortName" rule and the exact set of
/// tokens the in-memory `filter_and_sort` handled.
pub(crate) fn sort_primary(sort_by: Option<&str>) -> SortPrimary {
    sort_token_primary(SortField::first_of(sort_by.unwrap_or("SortName")))
}

/// One `SortBy` token → its [`SortPrimary`]. An unknown token (`None`) sorts
/// by `SortName` (V586).
fn sort_token_primary(field: Option<SortField>) -> SortPrimary {
    use pharos_core::SortKey;
    let Some(field) = field else {
        return SortPrimary::SortName;
    };
    match field {
        SortField::None | SortField::Default => SortPrimary::None,
        SortField::Random => SortPrimary::Random,
        SortField::DateCreated | SortField::DateAdded => SortPrimary::DateCreated,
        SortField::RuntimeTicks | SortField::Runtime => SortPrimary::Runtime,
        SortField::AlbumArtist => SortPrimary::AlbumArtist,
        SortField::Album => SortPrimary::Album,
        SortField::ParentIndexNumber | SortField::IndexNumber => SortPrimary::TrackOrder,
        // 004-books — a shelf view. `SeriesSortName` already means "group by
        // series" in Jellyfin; for a books library the series is the shelf and
        // the index is the volume.
        SortField::SeriesSortName => SortPrimary::BookSeriesOrder,
        SortField::PremiereDate => SortPrimary::Keyed(SortKey::PremiereDate),
        SortField::ProductionYear => SortPrimary::Keyed(SortKey::ProductionYear),
        SortField::CommunityRating => SortPrimary::Keyed(SortKey::CommunityRating),
        SortField::CriticRating => SortPrimary::Keyed(SortKey::CriticRating),
        SortField::ParentalRating => SortPrimary::Keyed(SortKey::ParentalRating),
        SortField::PlayCount => SortPrimary::Keyed(SortKey::PlayCount),
        SortField::DatePlayed => SortPrimary::Keyed(SortKey::DatePlayed),
        SortField::Name => SortPrimary::Name,
        SortField::SortName
        | SortField::AiredEpisodeOrder
        | SortField::Artist
        | SortField::OfficialRating
        | SortField::StartDate
        | SortField::IsFolder
        | SortField::IsUnplayed
        | SortField::IsPlayed
        | SortField::VideoBitRate
        | SortField::AirTime
        | SortField::Studio
        | SortField::IsFavoriteOrLiked
        | SortField::DateLastContentAdded
        | SortField::SeriesDatePlayed => SortPrimary::SortName,
    }
}

/// Parse a (possibly comma-separated) `SortOrder` into one `descending` flag
/// per token. Anything but `Descending` (case-insensitive) is ascending.
fn parse_sort_orders(sort_order: Option<&str>) -> Vec<bool> {
    sort_order
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.eq_ignore_ascii_case("Descending"))
        .collect()
}

/// Whether the first (or only) `SortOrder` token is `Descending`.
fn first_sort_order_descending(sort_order: Option<&str>) -> bool {
    parse_sort_orders(sort_order)
        .first()
        .copied()
        .unwrap_or(false)
}

/// `SortBy` tokens split on commas, blanks dropped; an unknown token stays
/// in position as `None` so it still occupies its `SortOrder` slot.
fn sort_tokens(sort_by: &str) -> Vec<Option<SortField>> {
    sort_by
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(SortField::from_wire)
        .collect()
}

/// Whether a request needs the per-key chain rather than the single-primary
/// shape. The single-primary shape reproduces the legacy results exactly for
/// one key (plus the tie-break tokens clients append, such as the
/// `ParentIndexNumber,IndexNumber,SortName` album/season order), so it stays
/// the path for those; a metadata key first, a second real key, or a
/// multi-valued `SortOrder` takes the chain.
fn sort_needs_chain(sort_by: Option<&str>, orders: &[bool]) -> bool {
    let Some(raw) = sort_by else {
        return false;
    };
    let tokens = sort_tokens(raw);
    let Some((first, rest)) = tokens.split_first() else {
        return false;
    };
    if orders.len() > 1 || matches!(sort_token_primary(*first), SortPrimary::Keyed(_)) {
        return true;
    }
    rest.iter().any(|t| {
        !matches!(
            *t,
            Some(
                SortField::SortName
                    | SortField::Name
                    | SortField::IndexNumber
                    | SortField::ParentIndexNumber
            )
        )
    })
}

/// Whether `SortBy` token `i` sorts descending: it takes `SortOrder` token `i`,
/// a shorter list repeats its last entry, an absent one is ascending —
/// Jellyfin's rule.
fn sort_desc_at(orders: &[bool], i: usize) -> bool {
    orders
        .get(i)
        .or_else(|| orders.last())
        .copied()
        .unwrap_or(false)
}

/// One sortable value of a synthesised row (a series tile, an album). `Missing`
/// is smallest, like NULL in the SQL chain, so an unknown year or rating lands
/// at the same end as it does for stored rows.
#[derive(Debug, Clone, PartialEq)]
enum SortVal {
    Missing,
    Int(i64),
    Float(f64),
    Text(String),
}

impl SortVal {
    fn cmp_to(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self, other) {
            (Self::Missing, Self::Missing) => Ordering::Equal,
            (Self::Missing, _) => Ordering::Less,
            (_, Self::Missing) => Ordering::Greater,
            (Self::Int(a), Self::Int(b)) => a.cmp(b),
            (Self::Float(a), Self::Float(b)) => a.total_cmp(b),
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
            // A key yields one variant for every row, so this is unreachable
            // in practice; equal keeps the sort total rather than panicking.
            _ => Ordering::Equal,
        }
    }

    fn opt_int(v: Option<i64>) -> Self {
        v.map_or(Self::Missing, Self::Int)
    }

    fn opt_float(v: Option<f32>) -> Self {
        v.map_or(Self::Missing, |f| Self::Float(f64::from(f)))
    }
}

/// Order two synthesised rows by `chain`; `value` yields a row's value for a
/// key. The caller keeps its own stable order as the final tiebreak.
fn compare_by_chain<T>(
    a: &T,
    b: &T,
    chain: &[(pharos_core::SortKey, pharos_core::SortDir)],
    value: impl Fn(&T, pharos_core::SortKey) -> SortVal,
) -> std::cmp::Ordering {
    for (key, dir) in chain {
        let ord = value(a, *key).cmp_to(&value(b, *key));
        let ord = match dir {
            pharos_core::SortDir::Asc => ord,
            pharos_core::SortDir::Desc => ord.reverse(),
        };
        if ord.is_ne() {
            return ord;
        }
    }
    std::cmp::Ordering::Equal
}

/// Unix seconds of 1 January `year` (UTC), for ranking a bare year against
/// full premiere dates.
fn year_start_epoch(year: i32) -> i64 {
    let y = i64::from(year) - 1;
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    // Day-of-year of 1 January in a March-based year is 306.
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + 306;
    (era * 146_097 + doe - 719_468) * 86_400
}

/// The `(key, direction)` chain for a multi-key `SortBy`, each token paired
/// with its `SortOrder` token (a shorter list repeats its last entry, an
/// absent one is ascending — Jellyfin's rule). The caller's builder appends
/// the `id` tiebreak.
fn sort_chain(
    sort_by: &str,
    orders: &[bool],
    episode_scoped: bool,
) -> Vec<(pharos_core::SortKey, pharos_core::SortDir)> {
    use pharos_core::{SortDir, SortKey};
    let mut chain: Vec<(SortKey, SortDir)> = Vec::new();
    for (i, token) in sort_tokens(sort_by).into_iter().enumerate() {
        let dir = if sort_desc_at(orders, i) {
            SortDir::Desc
        } else {
            SortDir::Asc
        };
        let keys: Vec<SortKey> = match (token, sort_token_primary(token)) {
            (Some(SortField::ParentIndexNumber), _) if episode_scoped => {
                vec![SortKey::SeasonNumber]
            }
            (Some(SortField::ParentIndexNumber), _) => vec![SortKey::DiscNumber],
            (Some(SortField::IndexNumber), _) if episode_scoped => vec![SortKey::IndexNumber],
            (Some(SortField::IndexNumber), _) => vec![SortKey::TrackNumber],
            (_, SortPrimary::None | SortPrimary::Random) => Vec::new(),
            (_, SortPrimary::DateCreated) => vec![SortKey::DateCreated],
            (_, SortPrimary::Runtime) => vec![SortKey::Runtime],
            (_, SortPrimary::AlbumArtist) => vec![SortKey::AlbumArtist],
            (_, SortPrimary::Album) => vec![SortKey::Album],
            (_, SortPrimary::BookSeriesOrder) => {
                vec![SortKey::BookSeries, SortKey::BookSeriesIndex]
            }
            (_, SortPrimary::Keyed(key)) => vec![key],
            (_, SortPrimary::Name) => vec![SortKey::Name],
            (_, SortPrimary::TrackOrder | SortPrimary::SortName) => vec![SortKey::SortName],
        };
        for key in keys {
            if !chain.iter().any(|(k, _)| *k == key) {
                chain.push((key, dir));
            }
        }
    }
    chain
}

/// T68 — narrow a built [`MediaQuery`] to what the requesting user's policy
/// permits: the library allow-list (`EnabledFolders`), the parental-rating
/// ceiling (`MaxParentalRating`) and the tag lists (`BlockedTags`,
/// `AllowedTags`, B266). Applied to the query (not a post-filter) so
/// `TotalRecordCount` and paging stay honest. A no-op for an unrestricted
/// (default) policy.
pub(crate) fn apply_policy_scope(
    mq: &mut pharos_core::MediaQuery,
    policy: &pharos_core::UserPolicy,
    ratings: &crate::parental::ParentalRatingMap,
) {
    // V1607: a video whose extra classification is pending is withheld
    // from any restricted viewer, as a read of it by id is.
    if !crate::services::library::hides_nothing(policy) {
        mq.filters.extras_settled = true;
    }
    if !policy.enable_all_folders {
        if policy.enabled_folders.is_empty() {
            // Restricted to *no* library: the query's explicit "match
            // nothing" (an empty allow-list means "unrestricted" to the
            // store). B1594: this was a NUL-carrying sentinel wire id, which
            // Postgres refuses as a text parameter, so every listing for
            // such an account answered 500 there.
            mq.filters.ids_present = true;
            mq.filters.ids.clear();
        } else {
            mq.allowed_library_wire_ids = policy.enabled_folders.clone();
        }
    }
    if let Some(max) = policy.max_parental_rating {
        mq.parental = Some(pharos_core::ParentalScope {
            allowed_ratings_lc: ratings.allowed_ratings_lc(max),
            // Jellyfin's BlockUnratedItems is a per-type list; pharos applies it
            // coarsely — any entry blocks unrated items for this user.
            block_unrated: !policy.block_unrated_items.is_empty(),
        });
    }
    if !policy.blocked_tags.is_empty() || !policy.allowed_tags.is_empty() {
        let lowercase = |tags: &[String]| tags.iter().map(|t| t.to_lowercase()).collect();
        mq.tag_scope = Some(pharos_core::TagScope {
            blocked_lc: lowercase(&policy.blocked_tags),
            allowed_lc: lowercase(&policy.allowed_tags),
        });
    }
}

/// Translate the (already parent-resolved) `ListQuery` into a [`MediaQuery`].
/// `force_unpaged` (the Random path) drops LIMIT/OFFSET so the caller can
/// shuffle + page in memory. The sort chain reproduces the legacy
/// stable-sort-then-conditional-reverse tiebreak semantics exactly (id is a
/// unique final tiebreak, so the builder's appended `id ASC` is a harmless
/// no-op after an explicit `Id DESC`).
pub(crate) fn build_media_query(
    user_id: UserId,
    q: &ItemQuery,
    parent: &ParentResolution,
    force_unpaged: bool,
) -> pharos_core::MediaQuery {
    use pharos_core::{MediaFilters, MediaQuery, SortDir, SortKey};

    let mut mq = MediaQuery::default();

    // Parent pivot. PathPrefix folds into the residual `MediaFilters` built
    // below (see `path_prefix` there) — set the parent typed filter here.
    if let ParentResolution::Filter(pf) = parent {
        mq.parent = Some(pf.clone());
    }

    // IncludeItemTypes → kinds. The MatchesNothing case is applied AFTER the
    // residual filters are assigned below (`mq.filters = f`), which replaces
    // the whole struct and would otherwise discard it — the first version of
    // this fix set the flag here and the request still returned everything.
    let kind_filter = &q.kinds;
    if let KindFilter::Kinds(wanted) = kind_filter {
        mq.kinds = wanted.clone();
    }

    // One genre by name, through the entity join (the native filter bar).
    mq.genre_wire_id = q.genre.as_deref().map(pharos_core::genre_wire_id);

    // SearchTerm — case-insensitive substring on title.
    if let Some(term) = q.search_term.as_deref() {
        if !term.trim().is_empty() {
            mq.search_term = Some(term.to_string());
        }
    }

    // ?Tags= + user-data: applied in SQL on the normal (paged) path. On the
    // Random path (`force_unpaged`) they are LEFT OUT here and applied in
    // memory AFTER the shuffle, matching the legacy ordering (shuffle ran in
    // `filter_and_sort` ahead of the tag + user-data filters).
    if !force_unpaged {
        // ?Tags= — entity-join AND across tags.
        if let Some(raw) = q.tags.as_deref() {
            let ids: Vec<String> = raw
                .split(['|', ','])
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(pharos_core::tag_wire_id)
                .collect();
            mq.tag_wire_ids = ids;
        }

        // User-data predicates (Filters + IsFavorite/IsPlayed shortcuts).
        let mut udf = match q.filters.as_deref() {
            Some(raw) => UserDataFilter::parse(raw),
            None => UserDataFilter::default(),
        };
        if let Some(v) = q.is_favorite {
            udf.is_favorite = Some(v);
        }
        if let Some(v) = q.is_played {
            udf.is_played = Some(v);
        }
        if udf.is_active() {
            mq.user_data = pharos_core::UserDataQuery {
                user: Some(user_id),
                is_favorite: udf.is_favorite,
                is_played: udf.is_played,
                is_resumable: udf.is_resumable,
            };
        }
    }

    // Residual chip filters.
    let mut f = MediaFilters::default();
    // Media-root ParentId without a typed-library entity → path-prefix scope.
    if let ParentResolution::PathPrefix(p) = parent {
        f.path_prefix = Some(p.clone());
    }
    // LIB-C4 legacy ParentId=genre fallback → token-membership in the
    // probe.genre column (matches multi-genre strings like "Action, Sci-Fi").
    if let ParentResolution::GenreProbe(token) = parent {
        f.genre_probe_token = Some(token.clone());
    }
    if let Some(types) = q.exclude_item_types.as_deref() {
        f.exclude_kinds = ItemType::stored_kinds(types);
    }
    if let Some(raw) = q.media_types.as_deref() {
        let want_audio = raw
            .split(',')
            .any(|s| s.trim().eq_ignore_ascii_case("Audio"));
        let want_video = raw
            .split(',')
            .any(|s| s.trim().eq_ignore_ascii_case("Video"));
        let mut kinds: Vec<pharos_core::MediaKind> = Vec::new();
        if want_audio {
            kinds.push(pharos_core::MediaKind::Audio);
        }
        if want_video {
            kinds.push(pharos_core::MediaKind::Movie);
            kinds.push(pharos_core::MediaKind::Episode);
        }
        f.media_type_kinds = kinds;
    }
    f.has_subtitles = q.has_subtitles;
    f.audio_languages = split_csv(q.audio_languages.as_deref());
    f.subtitle_languages = split_csv(q.subtitle_languages.as_deref());
    f.is_4k = q.is_4k;
    f.is_hd = q.is_hd;
    f.is_3d = q.is_3d;
    f.book_readable = q.book_readable;
    f.min_width = q.min_width;
    f.max_width = q.max_width;
    f.min_index_number = q.min_index_number;
    f.max_index_number = q.max_index_number;
    f.name_starts_with = q
        .name_starts_with
        .clone()
        .or_else(|| q.name_starts_with_or_greater.clone());
    f.name_less_than = q.name_less_than.clone();
    if let Some(raw) = q.ids.as_deref() {
        f.ids_present = true;
        f.ids = raw
            .split(',')
            .map(str::trim)
            // ≤36 admits the dashed-GUID form; the old ≤20 guard (decimal
            // u64) silently dropped EVERY canonical 32-hex id, so any
            // /Items?ids= refetch returned zero rows — which crashed
            // jellyfin-web's SyncPlay queue load ("Cannot read properties
            // of undefined (reading 'Type')") and killed group playback
            // (B22).
            .filter(|s| s.len() <= 36)
            .filter_map(pharos_jellyfin_api::dto::parse_item_id)
            .collect();
    }
    if let Some(raw) = q.genres.as_deref() {
        f.genre_probe_names = raw
            .split(['|', ','])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
    }
    mq.filters = f;
    // "You asked for nothing" — the same shape an empty-but-present `Ids=`
    // uses, so a type pharos stores none of matches nothing instead of
    // everything. Must follow the assignment above.
    if matches!(kind_filter, KindFilter::MatchesNothing) {
        mq.filters.ids_present = true;
        mq.filters.ids.clear();
    }

    // Sort chain — replicate the in-memory stable-sort + conditional reverse.
    let primary = sort_primary(q.sort_by.as_deref());
    let orders = parse_sort_orders(q.sort_order.as_deref());
    let descending = orders.first().copied().unwrap_or(false);
    let collection_parent = matches!(
        parent,
        ParentResolution::Filter(pharos_core::ParentFilter::Collection { .. })
    );
    // B99 — an episode-scoped query (IncludeItemTypes=Episode, or a Series /
    // Season parent) has no meaningful "SortName": ordering by episode TITLE
    // alphabetises the season. Google TV pages a season via
    // /Items?ParentId=<season>&IncludeItemTypes=Episode with NO SortBy, so it
    // fell through to the SortName default and showed Show AL
    // S1 as E7 "A Human Work", E3 "A Transfer", E18 "Ambivalence"… (alphabetical).
    // Reused by the explicit-`ParentIndexNumber,IndexNumber` branch below.
    let episode_scoped = mq.kinds.iter().any(|k| matches!(k, MediaKind::Episode))
        || matches!(
            mq.parent,
            Some(
                pharos_core::ParentFilter::Series { .. } | pharos_core::ParentFilter::Season { .. }
            )
        );
    // With no explicit SortBy: a collection keeps its curated order (the query
    // builder prepends the membership sort_order, so leave `sort` empty); an
    // episode list defaults to (season, episode) — the same chain the explicit
    // token resolves to; everything else keeps the SortName default.
    let effective_primary = if q.sort_by.is_none() {
        if collection_parent {
            SortPrimary::None
        } else if episode_scoped {
            SortPrimary::TrackOrder
        } else {
            primary
        }
    } else {
        primary
    };
    let legacy_sort = match effective_primary {
        SortPrimary::None | SortPrimary::Random => Vec::new(),
        SortPrimary::Name => {
            if descending {
                vec![(SortKey::Name, SortDir::Desc), (SortKey::Id, SortDir::Desc)]
            } else {
                vec![(SortKey::Name, SortDir::Asc)]
            }
        }
        SortPrimary::SortName => {
            if descending {
                vec![
                    (SortKey::SortName, SortDir::Desc),
                    (SortKey::Id, SortDir::Desc),
                ]
            } else {
                vec![(SortKey::SortName, SortDir::Asc)]
            }
        }
        SortPrimary::DateCreated => {
            // Legacy baseline (ascending param) = created_at DESC, id DESC
            // (newest-first); the Descending param reverses to ASC/ASC.
            if descending {
                vec![(SortKey::DateCreated, SortDir::Asc)]
            } else {
                vec![
                    (SortKey::DateCreated, SortDir::Desc),
                    (SortKey::Id, SortDir::Desc),
                ]
            }
        }
        // Always routed through `sort_chain` (see `sort_needs_chain`).
        SortPrimary::Keyed(_) => Vec::new(),
        SortPrimary::Runtime => {
            if descending {
                vec![
                    (SortKey::Runtime, SortDir::Desc),
                    (SortKey::Id, SortDir::Desc),
                ]
            } else {
                vec![(SortKey::Runtime, SortDir::Asc)]
            }
        }
        SortPrimary::AlbumArtist => {
            if descending {
                vec![
                    (SortKey::AlbumArtist, SortDir::Desc),
                    (SortKey::SortName, SortDir::Desc),
                    (SortKey::Id, SortDir::Desc),
                ]
            } else {
                vec![
                    (SortKey::AlbumArtist, SortDir::Asc),
                    (SortKey::SortName, SortDir::Asc),
                ]
            }
        }
        SortPrimary::Album => {
            if descending {
                vec![
                    (SortKey::Album, SortDir::Desc),
                    (SortKey::SortName, SortDir::Desc),
                    (SortKey::Id, SortDir::Desc),
                ]
            } else {
                vec![
                    (SortKey::Album, SortDir::Asc),
                    (SortKey::SortName, SortDir::Asc),
                ]
            }
        }
        SortPrimary::BookSeriesOrder => {
            // Series, then volume, then title. An unnumbered volume sorts last
            // within its series — the store's column expression coalesces NULL
            // to a sentinel so both backends agree on that, rather than SQLite
            // putting it first and Postgres last.
            if descending {
                vec![
                    (SortKey::BookSeries, SortDir::Desc),
                    (SortKey::BookSeriesIndex, SortDir::Desc),
                    (SortKey::SortName, SortDir::Desc),
                    (SortKey::Id, SortDir::Desc),
                ]
            } else {
                vec![
                    (SortKey::BookSeries, SortDir::Asc),
                    (SortKey::BookSeriesIndex, SortDir::Asc),
                    (SortKey::SortName, SortDir::Asc),
                ]
            }
        }
        SortPrimary::TrackOrder => {
            // `SortBy=ParentIndexNumber,IndexNumber` is TYPE-OVERLOADED in
            // Jellyfin: for an EPISODE it means (season, episode); for an
            // AUDIO track it means (disc, track). The Android TV kotlin SDK
            // sends this exact token for a season's episode list — mapping it
            // to the audio disc/track columns (NULL for episodes) collapsed
            // every episode to the Name/Id tiebreak, so a season came back
            // alphabetised-by-title / hash-ordered, not by episode number
            // (B87). Pick the column family by the query's kind/parent
            // (`episode_scoped`, computed once above).
            // Untagged rows (NULL disc/track/season) sort FIRST in SQLite ASC,
            // LAST in Postgres ASC — the builder emits the column verbatim, so
            // accept the minor backend divergence for untagged rows; tagged
            // rows order identically on both.
            if episode_scoped {
                if descending {
                    vec![
                        (SortKey::SeasonNumber, SortDir::Desc),
                        (SortKey::IndexNumber, SortDir::Desc),
                        (SortKey::SortName, SortDir::Desc),
                        (SortKey::Id, SortDir::Desc),
                    ]
                } else {
                    vec![
                        (SortKey::SeasonNumber, SortDir::Asc),
                        (SortKey::IndexNumber, SortDir::Asc),
                        (SortKey::SortName, SortDir::Asc),
                    ]
                }
            } else if descending {
                vec![
                    (SortKey::DiscNumber, SortDir::Desc),
                    (SortKey::TrackNumber, SortDir::Desc),
                    (SortKey::SortName, SortDir::Desc),
                    (SortKey::Id, SortDir::Desc),
                ]
            } else {
                vec![
                    (SortKey::DiscNumber, SortDir::Asc),
                    (SortKey::TrackNumber, SortDir::Asc),
                    (SortKey::SortName, SortDir::Asc),
                ]
            }
        }
    };

    mq.sort = match q.sort_by.as_deref() {
        Some(raw)
            if sort_needs_chain(Some(raw), &orders)
                && !matches!(effective_primary, SortPrimary::Random) =>
        {
            sort_chain(raw, &orders, episode_scoped)
        }
        _ => legacy_sort,
    };

    // PlayCount / DatePlayed read the requesting user's user_data row.
    if mq.user_data.user.is_none()
        && mq
            .sort
            .iter()
            .any(|(k, _)| matches!(k, SortKey::PlayCount | SortKey::DatePlayed))
    {
        mq.user_data.user = Some(user_id);
    }

    // Pagination — SQL paginates unless the Random path needs the full set.
    if force_unpaged {
        mq.start_index = 0;
        mq.limit = None;
    } else {
        mq.start_index = u64::from(q.start_index);
        // Absent Limit → None → no SQL LIMIT (return every matching row).
        mq.limit = q.limit;
    }
    mq
}

/// Build the `ItemsResultDto` for a resolved page of items: bulk user-data
/// lookup, per-item DTO with trickplay, then parent-id fill. Mirrors the
/// legacy `paginate` DTO assembly exactly (same field set, same order).
pub(crate) async fn build_items_page(
    state: &AppState,
    user_id: UserId,
    page: &[MediaItem],
    total: u32,
    start_index: u32,
) -> Result<ItemsResultDto, actix_web::Error> {
    build_items_page_with_fields(state, user_id, page, total, start_index, None).await
}

/// T67 — `build_items_page`, plus optional per-row hydration of the
/// join-backed `People` / `Studios` / `Tags` arrays when the client's
/// Jellyfin `Fields` requests them. Those are omitted by default (the
/// grid doesn't need cast/crew) because each is one indexed query per row;
/// a `Fields=People` request (the cast-on-cards view) opts into the cost.
pub(crate) async fn build_items_page_with_fields(
    state: &AppState,
    user_id: UserId,
    page: &[MediaItem],
    total: u32,
    start_index: u32,
    fields: Option<&str>,
) -> Result<ItemsResultDto, actix_web::Error> {
    use pharos_core::{PersonStore, StudioStore, TagStore};
    let want_people = fields_requests(fields, "People");
    let want_studios = fields_requests(fields, "Studios");
    let want_tags = fields_requests(fields, "Tags");
    // FR-003 — `Path` is what all three jellyfin-web book readers gate on. The
    // client asks as `Fields=CanDownload,Path`. `fields_requests` compares
    // case-insensitively and `CiQuery` binds the parameter KEY case-insensitively,
    // so `fields=path` works as well as `Fields=Path` (V69).
    let want_path = fields_requests(fields, "Path");
    let ids: Vec<u64> = page.iter().map(|i| i.id).collect();
    let user_data = state
        .stores
        .user_data_bulk(user_id, &ids)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let mut items: Vec<BaseItemDto> = Vec::with_capacity(page.len());
    for (i, item) in page.iter().enumerate() {
        let ud = user_data.get(i).copied().unwrap_or_default();
        let mut dto = BaseItemDto::from_domain_with_user_data(item, &state.server_id, ud)
            .with_converted_book(
                crate::book_convert::converted_book_path(state.books.as_ref(), item).as_deref(),
            )
            .with_trickplay(
                &item.probe,
                &state.generated_trickplay_widths(item.id),
                state.trickplay_interval_ms,
            );
        // Best-effort per-row enrichment: a store error just leaves the
        // array empty, never a 500 (mirrors the detail path).
        if want_people {
            if let Ok(p) = state.stores.people_for_item(item.id).await {
                dto = dto.with_people(&p);
            }
        }
        if want_studios {
            if let Ok(s) = state.stores.studios_for_item(item.id).await {
                dto = dto.with_studios(&s);
            }
        }
        if want_tags {
            if let Ok(t) = state.stores.tags_for_item(item.id).await {
                dto = dto.with_tags(&t);
            }
        }
        if want_path {
            // A converted Kindle book keeps advertising its EPUB here.
            // `Fields=Path` asks for the item's path, and for this item that
            // IS the converted file — re-stamping the `.azw3` would undo the
            // reader gate two lines after setting it.
            dto = dto.with_path(
                crate::book_convert::converted_book_path(state.books.as_ref(), item)
                    .as_deref()
                    .unwrap_or(&item.path),
            );
        }
        items.push(dto);
    }
    let refs: Vec<&MediaItem> = page.iter().collect();
    fill_parent_ids(state, &mut items, &refs);
    Ok(ItemsResultDto {
        items,
        total_record_count: total,
        start_index,
    })
}

/// Whether the comma-separated Jellyfin `Fields` value requests `name`
/// (case-insensitive). `ItemCounts`, `PrimaryImageAspectRatio`, … are
/// ignored here — only the join-backed arrays this builder can hydrate.
fn fields_requests(fields: Option<&str>, name: &str) -> bool {
    fields.is_some_and(|f| {
        f.split(',')
            .map(str::trim)
            .any(|t| t.eq_ignore_ascii_case(name))
    })
}

/// Returns the seed used for `SortBy=Random`. When the client passes
/// `SortSeed`, honour it (clients use this to keep pagination stable
/// across requests). Otherwise derive from the bearer's user id so
/// the order is stable per-user within a session.
pub(crate) fn effective_sort_seed(q: &ItemQuery, user_id: UserId) -> u64 {
    if let Some(s) = q.sort_seed {
        return s | 1;
    }
    // Fold UUID bytes into a u64 — `as u64` slice is enough for a
    // shuffle seed; cryptographic strength is not required.
    let bytes = user_id.0.as_bytes();
    let mut buf = [0u8; 8];
    buf.copy_from_slice(&bytes[..8]);
    u64::from_le_bytes(buf) | 1
}

/// Filter the list by per-user UserData state (favorite / played /
/// resumable). One bulk UserData lookup for the full set when active;
/// no extra IO when the Filters parameter is empty.
pub(crate) async fn apply_userdata_filter(
    state: &AppState,
    user_id: UserId,
    items: Vec<pharos_core::MediaId>,
    q: &ItemQuery,
) -> Result<Vec<pharos_core::MediaId>, pharos_core::DomainError> {
    let mut f = match q.filters.as_deref() {
        Some(raw) => UserDataFilter::parse(raw),
        None => UserDataFilter::default(),
    };
    // Direct boolean shortcuts fold into the same filter so a single
    // bulk-userdata lookup serves both wire conventions.
    if let Some(v) = q.is_favorite {
        f.is_favorite = Some(v);
    }
    if let Some(v) = q.is_played {
        f.is_played = Some(v);
    }
    if !f.is_active() {
        return Ok(items);
    }
    let user_data = state.stores.user_data_bulk(user_id, &items).await?;
    let kept: Vec<pharos_core::MediaId> = items
        .into_iter()
        .enumerate()
        .filter_map(|(i, item)| {
            let ud = user_data.get(i).copied().unwrap_or_default();
            if f.matches(ud) {
                Some(item)
            } else {
                None
            }
        })
        .collect();
    Ok(kept)
}

/// LIB-C6 — apply the `?Tags=a,b` filter (AND across the listed tags): an
/// item passes only when it carries EVERY requested tag. Resolved through
/// the `item_tags` join (tags have no probe column), so the filter lives
/// here in the async path rather than in the sync `filter_and_sort`. A
/// no-op when `Tags` is absent/empty — no extra IO. A tag name that
/// matches no row contributes an empty id set, so the AND intersection
/// collapses to nothing (the correct "no item has this tag" result).
pub(crate) async fn apply_tags_filter(
    state: &AppState,
    items: Vec<pharos_core::MediaId>,
    q: &ItemQuery,
) -> Result<Vec<pharos_core::MediaId>, pharos_core::DomainError> {
    use pharos_core::TagStore;
    let Some(raw) = q.tags.as_deref() else {
        return Ok(items);
    };
    let wanted: Vec<String> = raw
        .split(['|', ','])
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect();
    if wanted.is_empty() {
        return Ok(items);
    }
    // Intersect the tagged-item sets across every requested tag (AND).
    let mut keep: Option<std::collections::HashSet<pharos_core::MediaId>> = None;
    for name in &wanted {
        let wire_id = pharos_core::tag_wire_id(name);
        let ids = state.stores.item_ids_for_tag(&wire_id).await?;
        let set: std::collections::HashSet<pharos_core::MediaId> = ids.into_iter().collect();
        keep = Some(match keep {
            None => set,
            Some(acc) => acc.intersection(&set).copied().collect(),
        });
    }
    let keep = keep.unwrap_or_default();
    Ok(items.into_iter().filter(|id| keep.contains(id)).collect())
}

/// xorshift64 Fisher–Yates. Deterministic for a given seed — same
/// `(items, seed)` yields the same permutation. Caller threads a
/// seed (from `?SortSeed=` or the bearer's user id) so /Items?
/// SortBy=Random pagination doesn't reshuffle between page requests.
pub(crate) fn shuffle_in_place<T>(items: &mut [T], seed: u64) {
    // xorshift64 reqs non-zero state; caller forces low bit.
    let mut state = seed | 1;
    for i in (1..items.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let j = (state as usize) % (i + 1);
        items.swap(i, j);
    }
}

/// B32 — resolve a synth MusicAlbum / MusicArtist wire id to the same DTO
/// shape the `/Albums` + `/Artists` list builders emit (plus `ChildCount` for
/// albums so the detail header shows a track count). `None` when the id names
/// neither. Names are recovered by hashing the store's distinct candidates —
/// the same pattern `resolve_parent_filter` uses, so any id that resolves as
/// a `ParentId` also resolves as a single item (and vice versa).
/// B156 — resolve a genre wire id (`genres.wire_id`, i.e. `genre_id_for(name)`)
/// to the same folder DTO the `/Genres` + `/MusicGenres` list builders emit.
/// `None` when the id names no genre row.
///
/// The `Type` follows membership rather than the endpoint the client happened
/// to come from: a genre carried ONLY by audio is a `MusicGenre`, anything else
/// a `Genre`. Getting this wrong sends jellyfin-web down the wrong detail
/// renderer (a music genre rendered as a video Genre lists nothing).
async fn synth_genre(
    state: &AppState,
    user: &pharos_core::User,
    id_str: &str,
) -> Result<Option<serde_json::Value>, actix_web::Error> {
    use pharos_core::GenreStore;
    let ise = |e: pharos_core::DomainError| error::ErrorInternalServerError(e.to_string());
    let rows = state.stores.genres_with_counts().await.map_err(ise)?;
    let Some(gc) = rows.iter().find(|gc| gc.genre.wire_id == id_str) else {
        return Ok(None);
    };
    // The count and the Type come only from items the user may see.
    let visible = match visible_entity(state, user, EntityKind::Genre, id_str)
        .await
        .map_err(ise)?
    {
        EntityView::All => None,
        EntityView::Visible(items) => Some(items),
        EntityView::Hidden => return Ok(None),
    };
    let count = match &visible {
        None => gc.item_count,
        Some(items) => u32::try_from(items.len()).unwrap_or(u32::MAX),
    };
    let all = match visible {
        None => state.list_items_cached().await.map_err(ise)?,
        Some(items) => std::sync::Arc::new(items),
    };
    let want = gc.genre.name.to_lowercase();
    let (mut audio, mut other) = (0u32, 0u32);
    for item in all.iter() {
        let Some(raw) = item.probe.genre.as_deref() else {
            continue;
        };
        if pharos_core::split_genre_field(raw)
            .into_iter()
            .any(|n| n.to_lowercase() == want)
        {
            if item.kind == MediaKind::Audio {
                audio += 1;
            } else {
                other += 1;
            }
        }
    }
    let kind = if audio > 0 && other == 0 {
        "MusicGenre"
    } else {
        "Genre"
    };
    Ok(Some(
        serde_json::to_value(SynthItemDto {
            child_count: Some(count),
            ..SynthItemDto::folder(
                gc.genre.wire_id.clone(),
                gc.genre.name.clone(),
                state.server_id.clone(),
                kind,
            )
        })
        .unwrap_or(serde_json::Value::Null),
    ))
}

/// An album or artist is shown to `user` only through tracks they may reach
/// (V187); with none, it answers 404 like an unknown id.
async fn synth_album_or_artist(
    state: &AppState,
    user: &pharos_core::User,
    id_str: &str,
) -> Result<Option<serde_json::Value>, actix_web::Error> {
    use crate::api::jellyfin::dto::{album_id_for, artist_id_for};
    let albums = state
        .stores
        .distinct_album_names()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    if let Some(name) = albums.iter().find(|n| album_id_for(n) == id_str) {
        let all = state
            .list_items_cached()
            .await
            .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
        let mut tracks: Vec<_> = all
            .iter()
            .filter(|i| i.probe.album.as_deref() == Some(name.as_str()))
            .collect();
        crate::services::access::retain_visible(state, user, &mut tracks, |t| t.id, "album")
            .await
            .map_err(crate::api::jellyfin::access_error)?;
        if tracks.is_empty() {
            return Err(error::ErrorNotFound("not found"));
        }
        let artist = tracks.iter().find_map(|i| {
            i.probe
                .album_artist
                .clone()
                .or_else(|| i.probe.artist.clone())
        });
        // B78/V38 — typed SynthItemDto.
        let mut it = SynthItemDto {
            child_count: Some(tracks.len() as u32),
            // B157 — the same lookup the GRID uses (`synth_album_dto`), so the
            // detail header shows the cover the tile already showed. An empty
            // map here serialises as `"ImageTags": {}`, which reads to every
            // client as no image at all.
            image_tags: crate::api::jellyfin::images::synth_primary_tag(state, id_str).await,
            backdrop_image_tags: Some(Vec::new()),
            genres: Some(Vec::new()),
            tags: Some(Vec::new()),
            ..SynthItemDto::folder(
                id_str.to_string(),
                name.to_string(),
                state.server_id.clone(),
                ItemType::MusicAlbum.as_wire(),
            )
        };
        // B580 — an album sits under its artist, as the music browse
        // (library → artists → albums) has it, so a track's breadcrumb
        // trail climbs through both to the Music library. With no artist
        // tag the album sits straight under its library.
        it.parent_id = holding_library(state, &tracks);
        if let Some(a) = artist {
            let id = artist_id_for(&a);
            it.parent_id = Some(id.clone());
            // `Artists` (strings) as well as `AlbumArtists` (NameGuidPair) —
            // see SynthItemDto::artists for why the client needs both.
            it.artists = Some(vec![a.clone()]);
            it.album_artists = Some(vec![NameGuidPairDto {
                name: a.clone(),
                id,
            }]);
            it.album_artist = Some(a);
        }
        // B1441 — the same description the album's tile carries.
        it.overview = aggregate_albums(tracks.iter().copied(), |_| true, |i| state.is_audiobook(i))
            .into_iter()
            .next()
            .and_then(|a| a.overview());
        let mut dto = serde_json::to_value(it).unwrap_or(serde_json::Value::Null);
        let runtime_ms = tracks.iter().fold(0u64, |sum, t| {
            sum.saturating_add(t.probe.duration_ms.unwrap_or(0))
        });
        let audiobook = tracks.iter().any(|t| state.is_audiobook(t));
        mark_album(&mut dto, runtime_ms, audiobook);
        return Ok(Some(dto));
    }
    let artists = state
        .stores
        .distinct_artist_names()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    if let Some(name) = artists.iter().find(|n| artist_id_for(n) == id_str) {
        let all = state
            .list_items_cached()
            .await
            .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
        let mut tracks: Vec<_> = all
            .iter()
            .filter(|i| {
                i.probe.artist.as_deref() == Some(name.as_str())
                    || i.probe.album_artist.as_deref() == Some(name.as_str())
            })
            .collect();
        crate::services::access::retain_visible(state, user, &mut tracks, |t| t.id, "artist")
            .await
            .map_err(crate::api::jellyfin::access_error)?;
        if tracks.is_empty() {
            return Err(error::ErrorNotFound("not found"));
        }
        // B78/V38 — typed SynthItemDto.
        return Ok(Some(
            serde_json::to_value(SynthItemDto {
                // B157 — as above: the artist detail header needs the tag the
                // artist GRID already resolves.
                image_tags: crate::api::jellyfin::images::synth_primary_tag(state, id_str).await,
                backdrop_image_tags: Some(Vec::new()),
                genres: Some(Vec::new()),
                tags: Some(Vec::new()),
                // B580 — the library holding the artist's tracks.
                parent_id: holding_library(state, &tracks),
                ..SynthItemDto::folder(
                    id_str.to_string(),
                    name.to_string(),
                    state.server_id.clone(),
                    ItemType::MusicArtist.as_wire(),
                )
            })
            .unwrap_or(serde_json::Value::Null),
        ));
    }
    Ok(None)
}

/// `Fields` on the single-item fetch. Only `Path` is consulted today — the
/// detail path already attaches People / Studios / Tags unconditionally, but
/// `Path` stays gated so a filesystem path is never in a payload that did not
/// ask for one (FR-003, V9).
#[derive(serde::Deserialize, Default)]
struct ItemDetailQuery {
    #[serde(default)]
    fields: Option<String>,
}

async fn get_item(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
    q: CiQuery<ItemDetailQuery>,
) -> Result<impl Responder, actix_web::Error> {
    let id_str = path.into_inner();
    fetch_item_dto(&state, &id_str, &user.0, q.0.fields.as_deref()).await
}

async fn get_user_item(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<(String, String)>,
    q: CiQuery<ItemDetailQuery>,
) -> Result<impl Responder, actix_web::Error> {
    let (user_path, item_id) = path.into_inner();
    let bearer_id = user.0.id.0.simple().to_string();
    if user_path != bearer_id {
        return Err(error::ErrorForbidden("user mismatch"));
    }
    fetch_item_dto(&state, &item_id, &user.0, q.0.fields.as_deref()).await
}

/// The item a synthesised or entity wire id names (library view, series,
/// season, box set, playlist, album, artist, genre) as its Jellyfin JSON, with
/// the access rules of `/Items/{id}`. `None` when the id names none of them.
/// Shared by `/Items/{id}` and the native `Library.detail`, so the two APIs
/// answer alike.
pub(crate) async fn synth_item_json(
    state: &AppState,
    user: &pharos_core::User,
    id_str: &str,
) -> Result<Option<serde_json::Value>, actix_web::Error> {
    // T-fix-7 follow-up: synthesised library CollectionFolder ids.
    if let Some(view) = library_view_for_id(state, &user.policy, id_str).await {
        return Ok(Some(view));
    }
    if id_str == "00000000000000000000000000000000" && user.policy.allows_library(id_str) {
        return Ok(Some(all_media_placeholder(&state.server_id)));
    }
    // T-fix-18: synth Series + Season DTOs derived from any Episode item
    // whose series_id / season_id matches (one `store.list()`).
    if let Some(view) = synth_series_or_season(state, user, id_str).await? {
        return Ok(Some(view));
    }
    // LIB-C5 — a collection wire id resolves to its BoxSet BaseItemDto so
    // `/Items/{id}` on a box set returns the folder item.
    use pharos_core::CollectionStore;
    if let Some(collection) = state
        .stores
        .collection_by_wire_id(id_str)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?
    {
        // A box set is visible only through members the user may see (V200).
        let count = match visible_entity(state, user, EntityKind::Collection, id_str)
            .await
            .map_err(|e| error::ErrorInternalServerError(e.to_string()))?
        {
            EntityView::All => Some(
                state
                    .stores
                    .collection_items(id_str)
                    .await
                    .map(|m| m.len() as u32)
                    .unwrap_or(0),
            ),
            EntityView::Visible(items) => Some(u32::try_from(items.len()).unwrap_or(u32::MAX)),
            EntityView::Hidden => None,
        };
        if let Some(count) = count {
            return Ok(Some(to_json_value(&collection_dto(
                state,
                &collection,
                count,
            ))?));
        }
    }
    // T70 — a playlist wire id resolves to its Playlist BaseItemDto so
    // `/Items/{id}` on a playlist returns the folder item. Another user's
    // playlist falls through and answers as an id that names nothing.
    use pharos_core::PlaylistStore;
    let playlist = state
        .stores
        .playlist_by_wire_id(id_str)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let readable = match &playlist {
        Some(p) => {
            crate::services::access::check_playlist(
                state,
                user,
                p,
                crate::services::access::PlaylistAccess::Read,
                "item",
            )
            .await
        }
        None => false,
    };
    if let (Some(playlist), true) = (playlist, readable) {
        let count =
            crate::api::jellyfin::playlists::visible_entry_count(state, user, id_str).await?;
        return Ok(Some(to_json_value(
            &crate::api::jellyfin::playlists::playlist_dto(state, &playlist, count),
        )?));
    }
    // B32 — synth MusicAlbum / MusicArtist ids. Every list surface
    // (grids, a track's AlbumId/ArtistItems) emits these, and
    // jellyfin-web's audio detail page + playbackManager fetch them as
    // single items — a 400 here broke the whole music play flow (the
    // detail view aborted before the play button was wired). Same
    // one-way-hash recovery as `resolve_parent_filter`.
    if let Some(view) = synth_album_or_artist(state, user, id_str).await? {
        return Ok(Some(view));
    }
    if let Some(view) = synth_genre(state, user, id_str).await? {
        return Ok(Some(view));
    }
    // B156 — a genre wire id. `/Genres` and `/MusicGenres` hand these out
    // as tile ids, and opening a tile fetches the item before listing its
    // children; without this the fetch fell through to the numeric parse
    // and answered 400 "invalid id", which killed the genre page.

    Ok(None)
}

fn to_json_value<T: serde::Serialize>(v: &T) -> Result<serde_json::Value, actix_web::Error> {
    serde_json::to_value(v).map_err(|e| error::ErrorInternalServerError(e.to_string()))
}

async fn fetch_item_dto(
    state: &AppState,
    id_str: &str,
    user: &pharos_core::User,
    fields: Option<&str>,
) -> Result<HttpResponse, actix_web::Error> {
    // B85 — accept the dashed synth id the kotlin SDK sends: every synth /
    // entity resolution below compares against the dashless stored form, so a
    // dashed series/season/collection id would 404 the detail fetch and dead-end
    // Android TV navigation ("Go to Series", opening a show).
    let canonical = canonical_wire_id(id_str);
    let id_str: &str = canonical.as_ref();
    // A real media item id is numeric; every synthesised / entity wire id
    // (library CollectionFolder, Series/Season, BoxSet collection) is 32-hex
    // and never parses as u64. Some of those resolutions scan the whole library
    // (`synth_series_or_season` → `store.list()`), so gate them behind a
    // non-numeric id — otherwise EVERY item-detail + poster fetch paid a full
    // ~13k-row scan before reaching the cheap `get(id)` below.
    let numeric_id: Option<u64> = pharos_jellyfin_api::dto::parse_item_id(id_str);
    if numeric_id.is_none() {
        if let Some(view) = synth_item_json(state, user, id_str).await? {
            return Ok(crate::api::jellyfin::wire::json(&view));
        }
    }
    let id: u64 = numeric_id.ok_or_else(|| error::ErrorBadRequest("invalid id"))?;
    let (item, user_data) = crate::services::library::detail(state, user, id)
        .await
        .map_err(|e| {
            use crate::services::library::DetailError;
            match e {
                DetailError::Hidden(hidden) => crate::api::jellyfin::access_error(hidden),
                DetailError::NotFound => error::ErrorNotFound("not found"),
                DetailError::Store(e) => error::ErrorInternalServerError(e.to_string()),
            }
        })?;
    // The four lookups are independent, so they share one wait instead of
    // queueing on the pool one after another. Each is best-effort: a store
    // error just means that part is empty, never a 500.
    //
    // LIB-D5 — advertise ImageTags for any role with a recorded local
    // sidecar (D4) so clients request roles that are otherwise
    // upload-only (Logo/Banner/Art/Disc).
    // LIB-C2 — the item's cast/crew (item_people join, NFO order) for
    // BaseItemDto.People. LIB-C3 — its studios (item_studios join,
    // name-ordered). LIB-C6 — its tags (item_tags join, name-ordered).
    let (art, people, studios, tags) = {
        use pharos_core::{PersonStore, StudioStore, TagStore};
        tokio::join!(
            state.stores.artwork_for(id),
            state.stores.people_for_item(id),
            state.stores.studios_for_item(id),
            state.stores.tags_for_item(id),
        )
    };
    let local_art_roles: Vec<String> = match art {
        Ok(rows) => rows
            .into_iter()
            .filter(|(_, source, _)| source == "local")
            .map(|(role, _, _)| role)
            .collect(),
        Err(e) => {
            tracing::warn!(error = %e, media.id = id, "artwork lookup for image tags failed");
            Vec::new()
        }
    };
    let people: Vec<pharos_core::ItemPerson> = people.unwrap_or_else(|e| {
        tracing::warn!(error = %e, media.id = id, "people lookup for item failed");
        Vec::new()
    });
    let studios: Vec<pharos_core::Studio> = studios.unwrap_or_else(|e| {
        tracing::warn!(error = %e, media.id = id, "studios lookup for item failed");
        Vec::new()
    });
    let tags: Vec<pharos_core::Tag> = tags.unwrap_or_else(|e| {
        tracing::warn!(error = %e, media.id = id, "tags lookup for item failed");
        Vec::new()
    });
    let mut dto = BaseItemDto::from_domain_with_user_data(&item, &state.server_id, user_data)
        // THE load-bearing site for books: jellyfin-web's details page fetches
        // this route with NO `Fields`, hands the result to `playbackManager`,
        // and every reader's `canPlayItem` tests `item.Path` (B170/V117).
        .with_converted_book(
            crate::book_convert::converted_book_path(state.books.as_ref(), &item).as_deref(),
        )
        .with_trickplay(
            &item.probe,
            &state.generated_trickplay_widths(item.id),
            state.trickplay_interval_ms,
        )
        .with_local_artwork_tags(id, item.art_version, &local_art_roles)
        .with_people(&people)
        .with_studios(&studios)
        .with_tags(&tags);
    // FR-003 — gated, unlike the joins above, so the detail payload agrees with
    // the list payload: `Fields=Path` present on both, absent on both.
    if fields_requests(fields, "Path") {
        // Converted-aware for the same reason as the list path above: this
        // would otherwise overwrite the EPUB path set on construction.
        dto = dto.with_path(
            crate::book_convert::converted_book_path(state.books.as_ref(), &item)
                .as_deref()
                .unwrap_or(&item.path),
        );
    }
    Ok(crate::api::jellyfin::wire::json(&dto))
}

/// `GET /Items/{itemId}/Ancestors` — the breadcrumb trail jellyfin-web draws
/// on a detail page: a bare `BaseItemDto[]`, nearest parent first and the
/// library last (Jellyfin's `GetParents` order). An episode yields
/// season, series, library; a season yields series, library; a series, a
/// movie or a track yields its library. Libraries, box sets, playlists and
/// the other synthesised ids (albums, artists, genres) are top-level and
/// yield an empty array.
async fn item_ancestors(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> Result<impl Responder, actix_web::Error> {
    use crate::api::jellyfin::dto::{season_id_for_key, series_id_for_key};
    let raw = path.into_inner();
    let canonical = canonical_wire_id(&raw);
    let id_str: &str = canonical.as_ref();
    let internal = |e: pharos_core::DomainError| error::ErrorInternalServerError(e.to_string());

    // Wire ids of the ancestors, nearest first.
    let mut chain: Vec<String> = Vec::new();
    if let Some(id) = pharos_jellyfin_api::dto::parse_item_id(id_str) {
        crate::api::jellyfin::require_item_access(&state, &user.0, id, "item").await?;
        let item = state.stores.get(id).await.map_err(|e| match e {
            pharos_core::DomainError::NotFound(_) => error::ErrorNotFound("not found"),
            other => internal(other),
        })?;
        if let Some(series) = item
            .series
            .as_ref()
            .filter(|_| item.kind == MediaKind::Episode)
        {
            if let Some(season) = series.season_number {
                chain.push(season_id_for_key(
                    series.identity_folder(),
                    &series.series_name,
                    season,
                ));
            }
            chain.push(series_id_for_key(
                series.identity_folder(),
                &series.series_name,
            ));
        }
        chain.extend(library_parent_id(&state, &item));
    } else {
        // A synthesised show folder: borrow the chain of any episode it
        // groups, keeping only what sits above it.
        let all = state.list_items_cached().await.map_err(internal)?;
        for item in all.iter().filter(|i| i.kind == MediaKind::Episode) {
            let Some(series) = item.series.as_ref() else {
                continue;
            };
            let series_id = series_id_for_key(series.identity_folder(), &series.series_name);
            let season_id = series
                .season_number
                .map(|n| season_id_for_key(series.identity_folder(), &series.series_name, n));
            if season_id.as_deref() == Some(id_str) {
                chain.push(series_id);
            } else if series_id != id_str {
                continue;
            }
            chain.extend(library_parent_id(&state, item));
            break;
        }
    }

    let mut out: Vec<serde_json::Value> = Vec::with_capacity(chain.len());
    for wire_id in &chain {
        let dto = match library_view_for_id(&state, &user.0.policy, wire_id).await {
            Some(view) => Some(view),
            None => synth_series_or_season(&state, &user.0, wire_id).await?,
        };
        out.extend(dto);
    }
    Ok(crate::api::jellyfin::wire::json(&out))
}

/// If `id_str` matches the library id of any configured root, return
/// the same CollectionFolder JSON that `/Users/{u}/Views` emits.
async fn library_view_for_id(
    state: &AppState,
    policy: &pharos_core::UserPolicy,
    id_str: &str,
) -> Option<serde_json::Value> {
    visible_views(state, policy)
        .await
        .into_iter()
        .find(|v| v.get("Id").and_then(|i| i.as_str()) == Some(id_str))
}

/// B580 — the library a synthesised album or artist sits under: the one
/// holding most of its `tracks`, the lowest wire id on a tie. Album and
/// artist ids are names, so one can span libraries; counting keeps the
/// answer the same from one request to the next whatever order the tracks
/// come in.
fn holding_library(state: &AppState, tracks: &[&MediaItem]) -> Option<String> {
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for track in tracks {
        if let Some(library) = library_parent_id(state, track) {
            *counts.entry(library).or_default() += 1;
        }
    }
    // `max_by_key` keeps the last of equal maxima; iterate high to low so
    // that is the lowest id.
    counts
        .into_iter()
        .rev()
        .max_by_key(|(_, n)| *n)
        .map(|(library, _)| library)
}

/// Library-root id whose path prefixes this item, if any. Used to
/// post-fill `BaseItemDto.parent_id` for top-level items. The innermost
/// library wins, so a TV library nested in a mixed root owns its shows.
pub(crate) fn library_parent_id(state: &AppState, item: &MediaItem) -> Option<String> {
    let typed = state
        .libraries()
        .iter()
        .filter(|l| item.path.starts_with(&l.root_path))
        .max_by_key(|l| l.root_path.len())
        .map(|l| l.wire_id.clone());
    typed.or_else(|| {
        state
            .media_roots
            .iter()
            .filter(|r| item.path.starts_with(r))
            .max_by_key(|r| r.as_os_str().len())
            .map(|r| library_id_for_root(r))
    })
}

/// Walk a Vec<BaseItemDto> + matching items, post-filling ParentId
/// with the library root id when the DTO didn't already set
/// SeasonId / AlbumId.
fn fill_parent_ids(state: &AppState, dtos: &mut [BaseItemDto], items: &[&MediaItem]) {
    for (dto, item) in dtos.iter_mut().zip(items.iter()) {
        if dto.parent_id.is_none() {
            dto.parent_id = library_parent_id(state, item);
        }
    }
}

/// Look up `id_str` against the synthesised Series + Season ids
/// derived from every Episode in the store. Returns a Jellyfin-shaped
/// Series / Season BaseItem DTO when matched. `None` otherwise.
/// Which synthetic show-folder kind a `IncludeItemTypes=` browse asked for.
/// `None` unless the requested types are drawn EXCLUSIVELY from the virtual
/// show folders — a mixed request (e.g. `Series,Movie`) falls through to the
/// normal media query so real kinds still page from SQL.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShowFolderKind {
    Series,
    Season,
}

fn virtual_show_kind(include_item_types: Option<&str>) -> Option<ShowFolderKind> {
    let raw = include_item_types?;
    // Every requested type must be a virtual show folder for us to intercept.
    if !ItemType::list_is_only(raw, &[ItemType::Series, ItemType::Season]) {
        return None;
    }
    // Season wins when present (a Season browse is always scoped to a series).
    if ItemType::parse_list(raw).contains(&ItemType::Season) {
        Some(ShowFolderKind::Season)
    } else {
        Some(ShowFolderKind::Series)
    }
}

/// Collapse the scoped episodes into synthetic Series (or Season) folder tiles.
/// Returns `None` when the request is not an exclusively-virtual show browse,
/// so the caller falls through to the normal media query.
/// Does `name` fall in the letter-picker bucket `prefix_lower` (already
/// lower-cased)? Letters match a case-insensitive prefix; the "#" bucket
/// (jellyfin's non-alphabetic chip) matches names whose first character isn't
/// an ASCII letter (digits, symbols, CJK, …).
fn name_matches_letter(name: &str, prefix_lower: &str) -> bool {
    let name_lower = name.trim_start().to_lowercase();
    if prefix_lower == "#" {
        !name_lower
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
    } else {
        name_lower.starts_with(prefix_lower)
    }
}

/// What a synthesised Series tile can be sorted by.
#[derive(Debug, Default)]
struct ShowSortKeys {
    name: String,
    premiere_date: Option<i64>,
    production_year: Option<i64>,
    community_rating: Option<f32>,
    official_rating_rank: i32,
    /// Newest episode's `created_at`, so a show with a fresh episode surfaces
    /// in "recently added".
    created_at: Option<i64>,
}

impl ShowSortKeys {
    fn for_series(
        series: &pharos_core::SeriesInfo,
        meta: Option<&pharos_core::SeriesMetadata>,
    ) -> Self {
        let year = series.series_year.and_then(|y| i32::try_from(y).ok());
        Self {
            name: series.series_name.clone(),
            premiere_date: meta
                .and_then(|m| m.premiere_date)
                .or_else(|| year.map(year_start_epoch)),
            production_year: year.map(i64::from),
            community_rating: meta.and_then(|m| m.community_rating),
            official_rating_rank: meta
                .and_then(|m| m.official_rating.as_deref())
                .map_or(0, pharos_core::parental_rank::parental_rating_rank),
            created_at: None,
        }
    }

    fn supports(key: pharos_core::SortKey) -> bool {
        use pharos_core::SortKey;
        matches!(
            key,
            SortKey::Name
                | SortKey::SortName
                | SortKey::PremiereDate
                | SortKey::ProductionYear
                | SortKey::CommunityRating
                | SortKey::ParentalRating
                | SortKey::DateCreated
        )
    }

    fn value(&self, key: pharos_core::SortKey) -> SortVal {
        use pharos_core::SortKey;
        match key {
            SortKey::Name => SortVal::Text(self.name.to_lowercase()),
            SortKey::SortName => SortVal::Text(pharos_core::sort_name(&self.name)),
            SortKey::PremiereDate => SortVal::opt_int(self.premiere_date),
            SortKey::ProductionYear => SortVal::opt_int(self.production_year),
            SortKey::CommunityRating => SortVal::opt_float(self.community_rating),
            SortKey::ParentalRating => SortVal::Int(i64::from(self.official_rating_rank)),
            SortKey::DateCreated => SortVal::opt_int(self.created_at),
            _ => SortVal::Missing,
        }
    }
}

async fn maybe_list_virtual_shows(
    state: &AppState,
    user_id: UserId,
    policy: &pharos_core::UserPolicy,
    q: &ListQuery,
) -> Result<Option<HttpResponse>, actix_web::Error> {
    let Some(mode) = virtual_show_kind(q.include_item_types.as_deref()) else {
        return Ok(None);
    };
    let page = virtual_shows_page(
        state,
        user_id,
        policy,
        q.parent_id.as_deref(),
        mode,
        &q.into(),
    )
    .await?;
    Ok(Some(crate::api::jellyfin::wire::query_result(
        page.items,
        page.total,
        q.start_index,
    )))
}

/// One page of synthesised items (series, seasons, albums, artists) as their
/// Jellyfin DTOs, with the number of matches before paging. `/Items` encodes
/// it as a query result; the native `Library.query` reads each DTO into an
/// `ItemSummary`, so the two APIs list the same groups.
pub(crate) struct SynthPage {
    pub(crate) items: Vec<serde_json::Value>,
    pub(crate) total: u32,
}

/// `items` paged by `start` and `limit` (`None` is every item).
fn synth_page(mut items: Vec<serde_json::Value>, start: u32, limit: Option<u32>) -> SynthPage {
    let (total, window) = page_window(items.len(), start, limit);
    SynthPage {
        items: items.drain(window).collect(),
        total,
    }
}

/// The total of `len` items, and the range `start` and `limit` (`None` is
/// every item) page out of them.
fn page_window(len: usize, start: u32, limit: Option<u32>) -> (u32, std::ops::Range<usize>) {
    let total = u32::try_from(len).unwrap_or(u32::MAX);
    let start = (start as usize).min(len);
    let end = start
        .saturating_add(limit.map_or(usize::MAX, |l| l as usize))
        .min(len);
    (total, start..end)
}

/// The audio rows under `parent` that `user` may see, unpaged and unsorted:
/// the library, folder and parental scoping of the stored listing, for the
/// album and artist groupings to fold.
pub(crate) async fn scoped_tracks(
    state: &AppState,
    user: &pharos_core::User,
    parent: &ParentResolution,
) -> Result<Vec<MediaItem>, actix_web::Error> {
    if matches!(parent, ParentResolution::Empty) {
        return Ok(Vec::new());
    }
    let mut mq = build_media_query(user.id, &ItemQuery::default(), parent, true);
    apply_policy_scope(&mut mq, &user.policy, &state.parental_ratings);
    mq.kinds = vec![MediaKind::Audio];
    mq.limit = None;
    mq.start_index = 0;
    mq.sort = Vec::new();
    let (tracks, _total) = state
        .stores
        .query(&mq)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    Ok(tracks)
}

/// The shows, as (folder, name), of the episodes `user` may see whose title,
/// show name, artist or album hold every word of `needle` (B624/V558), each
/// once, unordered. `loose` looks for the words with typos.
pub(crate) async fn shows_matching(
    state: &AppState,
    user: &pharos_core::User,
    needle: &str,
    loose: bool,
) -> Result<Vec<(Option<String>, String)>, actix_web::Error> {
    let q = ItemQuery {
        search_term: Some(needle.to_owned()),
        ..ItemQuery::default()
    };
    let mut mq = build_media_query(user.id, &q, &ParentResolution::All, true);
    mq.search_loose = loose;
    apply_policy_scope(&mut mq, &user.policy, &state.parental_ratings);
    mq.kinds = vec![MediaKind::Episode];
    mq.limit = None;
    mq.start_index = 0;
    mq.sort = Vec::new();
    let (episodes, _total) = state
        .stores
        .query(&mq)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let mut shows: Vec<_> = episodes
        .into_iter()
        .filter_map(|e| e.series)
        .map(|s| (s.identity_folder().map(str::to_string), s.series_name))
        .collect();
    shows.sort();
    shows.dedup();
    Ok(shows)
}

/// A show, artist or album a search names, with how well it names it.
pub(crate) type Named = (pharos_core::fuzzy::Score, serde_json::Value);

/// The artists and albums `user` may see that hold every word of `needle`
/// (any case, any order, B624/V558), as DTOs with their scores: artists by
/// their name; albums by their name and album artist, so "go moby" names
/// "Go: The Very Best of Moby". The albums of an artist named exactly
/// `needle` come first, newest first, scored as that artist; then the
/// albums best named. At most `limit` of each. `loose` looks for the words
/// with typos.
pub(crate) async fn music_groups_named(
    state: &AppState,
    user: &pharos_core::User,
    needle: &str,
    limit: usize,
    loose: bool,
) -> Result<(Vec<Named>, Vec<Named>), actix_web::Error> {
    use pharos_core::fuzzy::score;
    // Only tracks whose title, artist or album hold the words can name a
    // matching artist or album, so the store narrows them first.
    let q = ItemQuery {
        search_term: Some(needle.to_owned()),
        ..ItemQuery::default()
    };
    let mut mq = build_media_query(user.id, &q, &ParentResolution::All, true);
    mq.search_loose = loose;
    apply_policy_scope(&mut mq, &user.policy, &state.parental_ratings);
    mq.kinds = vec![MediaKind::Audio];
    mq.limit = None;
    mq.start_index = 0;
    mq.sort = Vec::new();
    let (tracks, _total) = state
        .stores
        .query(&mq)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let mut artists: Vec<_> = filed_artist_names(&tracks)
        .into_iter()
        .filter_map(|name| Some((score(&[name], needle)?, name)))
        .collect();
    artists.sort();
    artists.truncate(limit);
    let exact: Vec<_> = artists
        .iter()
        .filter(|(rank, _)| rank.is_exact())
        .map(|(rank, name)| (*rank, *name))
        .collect();
    let mut own = aggregate_albums(
        &tracks,
        |i| exact.iter().any(|(_, a)| on_artist_page(i, a)),
        |i| state.is_audiobook(i),
    );
    own.sort_by(|a, b| b.year.cmp(&a.year).then_with(|| a.name.cmp(&b.name)));
    let own_rank = exact.first().map(|(rank, _)| *rank);
    let mut named: Vec<_> = aggregate_albums(&tracks, |_| true, |i| state.is_audiobook(i))
        .into_iter()
        .filter(|a| !own.iter().any(|o| o.name == a.name))
        .filter_map(|a| {
            let artist = a.album_artist.as_deref().unwrap_or("");
            Some((score(&[a.name.as_str(), artist], needle)?, a))
        })
        .collect();
    named.sort_by(|(x, a), (y, b)| x.cmp(y).then_with(|| a.name.cmp(&b.name)));
    let ranked = own
        .iter()
        .filter_map(|a| Some((own_rank?, a)))
        .chain(named.iter().map(|(rank, a)| (*rank, a)))
        .take(limit);
    let mut albums = Vec::with_capacity(limit);
    for (rank, a) in ranked {
        albums.push((rank, synth_album_dto(state, a).await));
    }
    let names: Vec<&str> = artists.iter().map(|(_, name)| *name).collect();
    let dtos = artist_dtos(state, &names).await;
    let artists = artists.iter().map(|(rank, _)| *rank).zip(dtos).collect();
    Ok((artists, albums))
}

/// What a music listing folds its tracks into.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum MusicGrouping {
    Album,
    Artist,
}

/// The albums or artists under `parent_id`, folded out of the stored tracks
/// there. Under an artist, albums are that artist's own (its artist page's
/// discography, without loose tracks); under a library or folder, every
/// album or artist with a track in it.
pub(crate) async fn music_groups_page(
    state: &AppState,
    user: &pharos_core::User,
    parent_id: Option<&str>,
    grouping: MusicGrouping,
    q: &ItemQuery,
) -> Result<SynthPage, actix_web::Error> {
    let parent = resolve_parent_filter(state, parent_id)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let tracks = scoped_tracks(state, user, &parent).await?;
    let artist = match &parent {
        ParentResolution::Filter(pharos_core::ParentFilter::Artist { name }) => Some(name.as_str()),
        _ => None,
    };
    // The letter picker filters by the group's own name, as the series
    // listing does, not by its tracks' titles.
    let prefix = q
        .name_starts_with
        .as_deref()
        .or(q.name_starts_with_or_greater.as_deref())
        .map(str::to_lowercase)
        .filter(|p| !p.is_empty());
    let named = |name: &str| {
        prefix
            .as_deref()
            .is_none_or(|p| name_matches_letter(name, p))
    };
    let marks = GroupMarks::read(state, user, &tracks, q.filters.as_deref()).await?;
    // Groups are sorted, filtered and paged on their names; only the page
    // returned is built into DTOs, each of which looks up an image tag.
    match grouping {
        MusicGrouping::Album => {
            let mut aggs = aggregate_albums(
                &tracks,
                |i| artist.is_none_or(|a| on_artist_page(i, a)),
                |i| state.is_audiobook(i),
            );
            sort_album_aggs(
                &mut aggs,
                q.sort_by.as_deref(),
                &parse_sort_orders(q.sort_order.as_deref()),
            );
            aggs.retain(|a| named(&a.name) && marks.keeps(MusicGrouping::Album, &a.name));
            let (total, window) = page_window(aggs.len(), q.start_index, q.limit);
            let mut items = Vec::with_capacity(window.len());
            for a in &aggs[window] {
                items.push(synth_album_dto(state, a).await);
            }
            Ok(SynthPage { items, total })
        }
        MusicGrouping::Artist => {
            let mut names = filed_artist_names(&tracks);
            if first_sort_order_descending(q.sort_order.as_deref()) {
                names.reverse();
            }
            names.retain(|n| named(n) && marks.keeps(MusicGrouping::Artist, n));
            let (total, window) = page_window(names.len(), q.start_index, q.limit);
            Ok(SynthPage {
                items: artist_dtos(state, &names[window]).await,
                total,
            })
        }
    }
}

/// A music listing's played and favourite filters (B1085), applied per
/// album and artist as the series listing applies them per series (B1081):
/// marking an album or artist marks every track under it, so it is played,
/// or a favourite, while every track is.
#[derive(Default)]
struct GroupMarks {
    wanted: UserDataFilter,
    /// The groups with a track that is not a favourite, and with one not
    /// played: albums by name, artists lower-cased (an artist matches its
    /// tracks in any case).
    unfavoured: GroupKeys,
    unplayed: GroupKeys,
}

#[derive(Default)]
struct GroupKeys {
    albums: std::collections::HashSet<String>,
    artists: std::collections::HashSet<String>,
}

impl GroupKeys {
    fn add(&mut self, track: &MediaItem) {
        if let Some(album) = track.probe.album.as_deref() {
            self.albums.insert(album.to_owned());
        }
        for name in [
            track.probe.artist.as_deref(),
            track.probe.album_artist.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            self.artists.insert(name.to_lowercase());
        }
    }

    fn has(&self, group: MusicGrouping, key: &str) -> bool {
        match group {
            MusicGrouping::Album => self.albums.contains(key),
            MusicGrouping::Artist => self.artists.contains(&key.to_lowercase()),
        }
    }
}

impl GroupMarks {
    /// The marks `filters` asks for, read for `tracks` in one bulk read; no
    /// read when it asks for neither.
    async fn read(
        state: &AppState,
        user: &pharos_core::User,
        tracks: &[MediaItem],
        filters: Option<&str>,
    ) -> Result<Self, actix_web::Error> {
        let wanted = filters.map(UserDataFilter::parse).unwrap_or_default();
        let mut marks = Self {
            wanted,
            ..Self::default()
        };
        if wanted.is_favorite.is_none() && wanted.is_played.is_none() {
            return Ok(marks);
        }
        let ids: Vec<u64> = tracks.iter().map(|t| t.id).collect();
        let user_data = state
            .stores
            .user_data_bulk(user.id, &ids)
            .await
            .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
        for (track, ud) in tracks.iter().zip(user_data) {
            if !ud.is_favorite {
                marks.unfavoured.add(track);
            }
            if !ud.played {
                marks.unplayed.add(track);
            }
        }
        Ok(marks)
    }

    /// Whether `group` named `key` stays listed: asked for a mark, only
    /// when every track under it has it; asked for its absence, when one
    /// lacks it.
    fn keeps(&self, group: MusicGrouping, key: &str) -> bool {
        let fits = |want: Option<bool>, lacking: &GroupKeys| {
            want.is_none_or(|want| want != lacking.has(group, key))
        };
        fits(self.wanted.is_favorite, &self.unfavoured)
            && fits(self.wanted.is_played, &self.unplayed)
    }
}

/// The series (or one series' seasons) under `parent_id`, folded out of the
/// stored episodes there: pharos stores no Series or Season row.
pub(crate) async fn virtual_shows_page(
    state: &AppState,
    user_id: UserId,
    policy: &pharos_core::UserPolicy,
    parent_id: Option<&str>,
    mode: ShowFolderKind,
    q: &ItemQuery,
) -> Result<SynthPage, actix_web::Error> {
    use crate::api::jellyfin::dto::series_id_for_key;
    use std::collections::{BTreeMap, HashMap, HashSet};

    // Reuse the full parent/search scoping the media query already implements:
    // fetch the matching EPISODES unpaged, then collapse them in memory. The
    // SearchTerm→series_name match means a `SearchTerm=Show U` browse
    // narrows to that show before collapsing.
    let parent = resolve_parent_filter(state, parent_id)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    if matches!(parent, ParentResolution::Empty) {
        return Ok(SynthPage {
            items: Vec::new(),
            total: 0,
        });
    }
    let mut mq = build_media_query(user_id, q, &parent, true);
    apply_policy_scope(&mut mq, policy, &state.parental_ratings);
    mq.kinds = vec![MediaKind::Episode];
    mq.limit = None;
    mq.start_index = 0;
    mq.sort = Vec::new();
    // The A-Z letter picker filters by NAME. These synthetic tiles are Series
    // (or Seasons), so the name is the *series name* — but the media query
    // filters `media_items.title` (the episode title). Applied there it would
    // pick series that merely *have* an episode titled "A…", not series *named*
    // "A…". Strip it from the episode query and re-apply it to the collapsed
    // series names below.
    let name_prefix = q
        .name_starts_with
        .as_deref()
        .or(q.name_starts_with_or_greater.as_deref())
        .map(|s| s.to_lowercase())
        .filter(|s| !s.is_empty());
    mq.filters.name_starts_with = None;
    // A series' genre is its show metadata's, not its episodes': applied to
    // the collapsed tiles below.
    mq.genre_wire_id = None;
    let genre = q.genre.as_deref().filter(|g| !g.is_empty());
    let (episodes, _total) = state
        .stores
        .query_shallow(&mq)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;

    let descending = first_sort_order_descending(q.sort_order.as_deref());

    // `Filters=IsPlayed` / `IsUnplayed` on series tiles: a series is played
    // once every episode in it is. `IsFavorite` / `IsNotFavorite` the same
    // way: marking a show a favourite marks every episode (B1081), so a show
    // is a favourite while every episode it has is. The episode query above
    // is unpaged, so its user-data filter was left out and is applied here
    // per series, from one bulk read.
    let wanted = q
        .filters
        .as_deref()
        .map(UserDataFilter::parse)
        .filter(|_| matches!(mode, ShowFolderKind::Series));
    let want_played = wanted.and_then(|f| f.is_played);
    let want_favorite = wanted.and_then(|f| f.is_favorite);
    // `IsResumable` on a series tile: started (an episode played or part
    // watched) and not finished (some episode unplayed), B1199/V1159.
    let want_started = wanted.is_some_and(|f| f.is_resumable);
    let mut unplayed_series: HashSet<String> = HashSet::new();
    let mut unfavoured_series: HashSet<String> = HashSet::new();
    let mut started_series: HashSet<String> = HashSet::new();
    if want_played.is_some() || want_favorite.is_some() || want_started {
        let ids: Vec<u64> = episodes.iter().map(|e| e.id).collect();
        let user_data = state
            .stores
            .user_data_bulk(user_id, &ids)
            .await
            .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
        for (ep, ud) in episodes.iter().zip(user_data) {
            let Some(series) = ep.series.as_ref() else {
                continue;
            };
            let key = || series_id_for_key(series.identity_folder(), &series.series_name);
            if !ud.played {
                unplayed_series.insert(key());
            }
            if !ud.is_favorite {
                unfavoured_series.insert(key());
            }
            if ud.played || ud.last_played_position_ticks > 0 {
                started_series.insert(key());
            }
        }
    }

    // B93 — child / recursive counts per key so the Series/Season folder DTOs
    // advertise ChildCount (a series' seasons, a season's episodes). Computed
    // over the FULL episode set (independent of the A-Z letter filter, which
    // only decides which tiles show).
    let mut series_seasons: HashMap<String, HashSet<u32>> = HashMap::new();
    let mut series_eps: HashMap<String, u32> = HashMap::new();
    let mut season_eps: HashMap<u32, u32> = HashMap::new();
    for ep in &episodes {
        let Some(series) = ep.series.as_ref() else {
            continue;
        };
        let skey = series_id_for_key(series.identity_folder(), &series.series_name);
        *series_eps.entry(skey.clone()).or_insert(0) += 1;
        if let Some(sn) = series.season_number {
            series_seasons.entry(skey).or_default().insert(sn);
            *season_eps.entry(sn).or_insert(0) += 1;
        }
    }

    // Build one representative DTO per distinct key, name-sorted.
    let mut reps: BTreeMap<String, (ShowSortKeys, serde_json::Value)> = BTreeMap::new();
    match mode {
        ShowFolderKind::Series => {
            use pharos_core::SeriesMetadataStore;
            // T9-series — batch-fetch provider-sourced show metadata for every
            // distinct series in ONE query (keyed by SeriesInfo::series_key —
            // folder-or-name — NOT the wire id), so each tile carries its
            // overview / genres / rating / provider ids without an N+1.
            let keys: Vec<String> = episodes
                .iter()
                .filter_map(|e| e.series.as_ref().map(|s| s.series_key().to_string()))
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            let mut meta_map = state
                .stores
                .series_metadata_by_keys(&keys)
                .await
                .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
            // ADR-0062 — each show's description in the user's language.
            crate::services::metadata_text::localize_series(state, user_id, &mut meta_map).await;
            for ep in &episodes {
                let Some(series) = ep.series.as_ref() else {
                    continue;
                };
                // A-Z letter picker: keep only series whose NAME matches the
                // clicked letter (the whole point of the jump nav).
                if let Some(pre) = name_prefix.as_deref() {
                    if !name_matches_letter(&series.series_name, pre) {
                        continue;
                    }
                }
                let skey = series_id_for_key(series.identity_folder(), &series.series_name);
                if want_played.is_some_and(|want| want == unplayed_series.contains(&skey)) {
                    continue;
                }
                if want_favorite.is_some_and(|want| want == unfavoured_series.contains(&skey)) {
                    continue;
                }
                if want_started
                    && !(started_series.contains(&skey) && unplayed_series.contains(&skey))
                {
                    continue;
                }
                let meta = meta_map.get(series.series_key());
                if let Some(want) = genre {
                    if !meta.is_some_and(|m| m.genres.iter().any(|g| g.eq_ignore_ascii_case(want)))
                    {
                        continue;
                    }
                }
                // Sort key: lowercase name for a stable case-insensitive order,
                // with the folder-keyed id appended so same-name shows in
                // distinct folders stay separate tiles.
                let sort_key = format!("{}\u{0}{}", series.series_name.to_ascii_lowercase(), skey);
                let season_count = series_seasons
                    .get(&skey)
                    .map(|s| s.len() as u32)
                    .unwrap_or(0);
                let episode_count = series_eps.get(&skey).copied().unwrap_or(0);
                let slot = reps.entry(sort_key).or_insert_with(|| {
                    (
                        ShowSortKeys::for_series(series, meta),
                        series_dto(
                            &state.server_id,
                            series,
                            season_count,
                            episode_count,
                            meta,
                            library_parent_id(state, ep),
                        ),
                    )
                });
                slot.0.created_at = slot.0.created_at.max(ep.created_at);
            }
        }
        ShowFolderKind::Season => {
            let course_roots = state.course_roots();
            for ep in &episodes {
                let Some(series) = ep.series.as_ref() else {
                    continue;
                };
                let Some(season_n) = series.season_number else {
                    continue;
                };
                // Zero-padded season number → ascending numeric order.
                let sort_key = format!("{season_n:06}");
                let episode_count = season_eps.get(&season_n).copied().unwrap_or(0);
                reps.entry(sort_key).or_insert_with(|| {
                    (
                        ShowSortKeys::default(),
                        season_dto(
                            &state.server_id,
                            series,
                            season_n,
                            &season_name(ep, season_n, &course_roots),
                            episode_count,
                        ),
                    )
                });
            }
        }
    }

    let mut rows: Vec<(ShowSortKeys, serde_json::Value)> = reps.into_values().collect();
    // Seasons keep their numeric order (only direction follows SortOrder); a
    // series list honours the requested keys, falling back to name order when
    // none of them applies to a series tile.
    let chain: Vec<_> = match (mode, q.sort_by.as_deref()) {
        (ShowFolderKind::Series, Some(raw)) => {
            sort_chain(raw, &parse_sort_orders(q.sort_order.as_deref()), false)
                .into_iter()
                .filter(|(key, _)| ShowSortKeys::supports(*key))
                .collect()
        }
        _ => Vec::new(),
    };
    if chain.is_empty() {
        if descending {
            rows.reverse();
        }
    } else {
        // Stable: ties keep the name-then-folder order the map produced.
        rows.sort_by(|a, b| compare_by_chain(&a.0, &b.0, &chain, ShowSortKeys::value));
    }
    let items: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|(keys, mut dto)| {
            // A series was added when its latest episode was: what the date
            // added order sorts it by, so the tile says so too (B317).
            if let (Some(at), true) = (keys.created_at, dto["DateCreated"].is_null()) {
                dto["DateCreated"] =
                    serde_json::Value::String(crate::api::jellyfin::dto::format_iso8601(at));
            }
            dto
        })
        .collect();
    Ok(synth_page(items, q.start_index, q.limit))
}

/// A series or season lives in one show folder, so one library: the episode
/// that matched decides whether `user` may see it (V187).
async fn synth_series_or_season(
    state: &AppState,
    user: &pharos_core::User,
    id_str: &str,
) -> Result<Option<serde_json::Value>, actix_web::Error> {
    use pharos_core::ParentFilter;
    let internal = |e: pharos_core::DomainError| error::ErrorInternalServerError(e.to_string());
    let filter = match synth_parent_filter(state, id_str).await.map_err(internal)? {
        Some(f @ (ParentFilter::Series { .. } | ParentFilter::Season { .. })) => f,
        _ => return Ok(None),
    };
    let season = match &filter {
        ParentFilter::Season { season, .. } => Some(*season),
        _ => None,
    };
    // Only the matched show's rows, without their stream and text fields:
    // the counts and the series key are all that is read from them.
    let mq = pharos_core::MediaQuery {
        parent: Some(filter),
        sort: vec![(pharos_core::SortKey::Id, pharos_core::SortDir::Asc)],
        ..Default::default()
    };
    let (rows, _) = state.stores.query_shallow(&mq).await.map_err(internal)?;
    let Some((item, series)) = rows.iter().find_map(|i| i.series.as_ref().map(|s| (i, s))) else {
        return Ok(None);
    };
    crate::api::jellyfin::require_item_access(state, user, item.id, "series").await?;
    if let Some(season_n) = season {
        // B93 — episodes in this season → the Season DTO's ChildCount.
        let episode_count = rows.iter().filter(|e| e.series.is_some()).count() as u32;
        return Ok(Some(season_dto(
            &state.server_id,
            series,
            season_n,
            &season_name(item, season_n, &state.course_roots()),
            episode_count,
        )));
    }
    // B93 — count the series' distinct seasons + total episodes so the
    // detail DTO advertises ChildCount / RecursiveItemCount.
    let mut seasons = std::collections::HashSet::new();
    let mut episode_count = 0u32;
    for e in rows.iter().filter(|e| matches!(e.kind, MediaKind::Episode)) {
        episode_count += 1;
        if let Some(sn) = e.series.as_ref().and_then(|s| s.season_number) {
            seasons.insert(sn);
        }
    }
    // T9-series — fold in the show's provider-sourced metadata.
    use pharos_core::SeriesMetadataStore;
    let mut meta_map = state
        .stores
        .series_metadata_by_keys(&[series.series_key().to_string()])
        .await
        .map_err(internal)?;
    // ADR-0062 — the show's description in the user's language.
    crate::services::metadata_text::localize_series(state, user.id, &mut meta_map).await;
    Ok(Some(series_dto(
        &state.server_id,
        series,
        seasons.len() as u32,
        episode_count,
        meta_map.get(series.series_key()),
        library_parent_id(state, item),
    )))
}

fn series_dto(
    server_id: &str,
    series: &pharos_core::SeriesInfo,
    season_count: u32,
    episode_count: u32,
    meta: Option<&pharos_core::SeriesMetadata>,
    library: Option<String>,
) -> serde_json::Value {
    use crate::api::jellyfin::dto::{format_iso8601, series_id_for_key};
    let id = series_id_for_key(series.identity_folder(), &series.series_name);
    // T9-series — fold in provider-sourced metadata when the enricher has
    // matched this show; a never-matched show renders the bare tile as before.
    let genres = meta.map(|m| m.genres.clone()).unwrap_or_default();
    let mut provider_ids = std::collections::BTreeMap::new();
    if let Some(m) = meta {
        if let Some(tmdb) = &m.provider_ids.tmdb {
            provider_ids.insert("Tmdb".to_string(), tmdb.clone());
        }
        if let Some(tvdb) = &m.provider_ids.tvdb {
            provider_ids.insert("Tvdb".to_string(), tvdb.clone());
        }
        if let Some(imdb) = &m.provider_ids.imdb {
            provider_ids.insert("Imdb".to_string(), imdb.clone());
        }
    }
    let overview = meta.and_then(|m| m.overview.clone());
    let community_rating = meta.and_then(|m| m.community_rating);
    let critic_rating = meta.and_then(|m| m.ratings.tomatometer).map(f32::from);
    let imdb_rating = meta.and_then(|m| m.ratings.imdb);
    let official_rating = meta.and_then(|m| m.official_rating.clone());
    let premiere_date = meta.and_then(|m| m.premiere_date).map(format_iso8601);
    // Advertise a Primary + Thumb tag so jellyfin-web requests the poster.
    // pharos has no stored Series row, so `/Items/{id}/Images/Primary` resolves
    // the synth id to a representative episode's frame (see images.rs). The tag
    // value is only a cache-buster; the stable id keeps client URLs constant.
    // B78/V38 — typed SeriesFolderDto. The Primary/Thumb/Backdrop tags are the
    // stable id (a cache-buster; images.rs resolves the synth id to a
    // representative episode frame). LIB-C11 — surface the folder-parsed year so
    // jellyfin-web tells same-name shows apart.
    let mut image_tags = std::collections::BTreeMap::new();
    image_tags.insert("Primary".to_string(), id.clone());
    image_tags.insert("Thumb".to_string(), id.clone());
    serde_json::to_value(SeriesFolderDto {
        name: series.series_name.clone(),
        server_id: server_id.to_string(),
        kind: ItemType::Series.as_wire(),
        media_type: "Unknown",
        is_folder: true,
        can_play: false,
        series_name: None,
        series_id: None,
        index_number: None,
        user_data: UserItemDataDto::folder(&id, false, 0, false),
        genres,
        genre_items: Vec::new(),
        tags: Vec::new(),
        studios: Vec::new(),
        production_locations: Some(Vec::new()),
        remote_trailers: Some(Vec::new()),
        chapters: Some(Vec::new()),
        image_tags,
        backdrop_image_tags: vec![id.clone()],
        provider_ids,
        production_year: series.series_year.map(|y| y as i32),
        overview,
        community_rating,
        critic_rating,
        imdb_rating,
        official_rating,
        premiere_date,
        // B93 — a series' direct children are its seasons; recursive = episodes.
        // Without ChildCount the Android TV app treats the show as empty.
        child_count: Some(season_count),
        recursive_item_count: Some(episode_count),
        // The library the show's episodes sit in, as Jellyfin reports it.
        parent_id: library,
        id,
    })
    .unwrap_or(serde_json::Value::Null)
}

/// A season's name: a course's module folder where it has a named one
/// (ADR-0126), else the show's "Season N".
fn season_name(
    episode: &MediaItem,
    season_n: u32,
    course_roots: &pharos_scanner::course::CourseRoots,
) -> String {
    use pharos_scanner::course;
    course::lesson(&episode.path, course_roots)
        .and_then(|lesson| lesson.series.series_folder)
        .and_then(|folder| course::module_title(&episode.path, std::path::Path::new(&folder)))
        .unwrap_or_else(|| crate::api::jellyfin::dto::season_display_name(season_n))
}

fn season_dto(
    server_id: &str,
    series: &pharos_core::SeriesInfo,
    season_number: u32,
    season_name: &str,
    episode_count: u32,
) -> serde_json::Value {
    use crate::api::jellyfin::dto::{season_id_for_key, series_id_for_key};
    let id = season_id_for_key(series.identity_folder(), &series.series_name, season_number);
    // B78/V38 — typed SeriesFolderDto (Season kind).
    let mut image_tags = std::collections::BTreeMap::new();
    image_tags.insert("Primary".to_string(), id.clone());
    serde_json::to_value(SeriesFolderDto {
        name: season_name.to_string(),
        server_id: server_id.to_string(),
        kind: ItemType::Season.as_wire(),
        media_type: "Unknown",
        is_folder: true,
        can_play: false,
        series_name: Some(series.series_name.clone()),
        series_id: Some(series_id_for_key(
            series.identity_folder(),
            &series.series_name,
        )),
        index_number: Some(season_number),
        user_data: UserItemDataDto::folder(&id, false, 0, false),
        genres: Vec::new(),
        genre_items: Vec::new(),
        tags: Vec::new(),
        studios: Vec::new(),
        production_locations: None,
        remote_trailers: None,
        chapters: None,
        image_tags,
        backdrop_image_tags: Vec::new(),
        provider_ids: std::collections::BTreeMap::new(),
        production_year: None,
        // Series-level metadata lives on the Series tile, not per-season.
        overview: None,
        community_rating: None,
        critic_rating: None,
        imdb_rating: None,
        official_rating: None,
        premiere_date: None,
        // B93 — a season's children are its episodes (ChildCount ==
        // RecursiveItemCount); ParentId links back to the series. The Android TV
        // app skips the episode fetch when a season advertises no ChildCount.
        child_count: Some(episode_count),
        recursive_item_count: Some(episode_count),
        parent_id: Some(series_id_for_key(
            series.identity_folder(),
            &series.series_name,
        )),
        id,
    })
    .unwrap_or(serde_json::Value::Null)
}

async fn list_user_items_resume(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
    req: actix_web::HttpRequest,
) -> Result<impl Responder, actix_web::Error> {
    let bearer_id = user.0.id.0.simple().to_string();
    if path.into_inner() != bearer_id {
        return Err(error::ErrorForbidden("user mismatch"));
    }
    resume_items(&state, &user, &req).await
}

/// `GET /UserItems/Resume` (B65) — the newer, path-less Resume alias the
/// Android/Google-TV app uses (jellyfin-web still uses
/// `/Users/{id}/Items/Resume`). Derives the user from the bearer; pharos only
/// registered the path form, so the TV's home-screen "Continue Watching" 404'd.
async fn user_items_resume(
    state: web::Data<AppState>,
    user: AuthUser,
    req: actix_web::HttpRequest,
) -> Result<impl Responder, actix_web::Error> {
    resume_items(&state, &user, &req).await
}

/// Shared core: the resumable-items list, filtered by the `MediaTypes` query
/// (Continue Watching/Listening/Reading rows), as a `BaseItemDto` result.
async fn resume_items(
    state: &AppState,
    user: &AuthUser,
    req: &actix_web::HttpRequest,
) -> Result<HttpResponse, actix_web::Error> {
    // jellyfin-web renders three home rows — Continue Watching / Listening /
    // Reading — from the SAME endpoint, distinguished only by a `MediaTypes`
    // filter (`Video` / `Audio` / `Book`). Honour it, else every row shows the
    // same items (e.g. movies under "Continue Reading"). Absent = no filter.
    let query_param = |name: &str| -> Option<&str> {
        req.query_string()
            .split('&')
            .filter_map(|kv| kv.split_once('='))
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v)
    };
    let kinds = media_types_filter(query_param("MediaTypes"));
    // B164 — honour `Limit`/`StartIndex`. This endpoint returned EVERY
    // resumable item however few the client asked for: jellyfin-web's home row
    // requests `Limit=12` and was served 86 items, 400 KB of JSON to render
    // twelve tiles. `TotalRecordCount` stays the unpaged total, which is what
    // Jellyfin means by it and what a client would page against.
    // Parsed wide and saturated, so a StartIndex past u32 is an empty page,
    // not a silent restart from the top.
    let int_param = |name: &str| {
        query_param(name)
            .and_then(|v| v.parse::<u64>().ok())
            .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
    };
    let page = crate::services::library::resume(
        state,
        &user.0,
        &kinds,
        int_param("StartIndex").unwrap_or(0),
        int_param("Limit"),
    )
    .await
    .map_err(|e| match e {
        crate::services::library::ListError::Hidden(hidden) => {
            crate::api::jellyfin::access_error(hidden)
        }
        crate::services::library::ListError::Store(e) => {
            error::ErrorInternalServerError(e.to_string())
        }
    })?;
    let dtos: Vec<BaseItemDto> = page
        .items
        .iter()
        .map(|(item, ud)| {
            BaseItemDto::from_domain_with_user_data(item, &state.server_id, *ud)
                .with_converted_book(
                    crate::book_convert::converted_book_path(state.books.as_ref(), item).as_deref(),
                )
                .with_trickplay(
                    &item.probe,
                    &state.generated_trickplay_widths(item.id),
                    state.trickplay_interval_ms,
                )
        })
        .collect();
    Ok(crate::api::jellyfin::wire::json(&ItemsResultDto {
        items: dtos,
        total_record_count: page.total,
        start_index: page.start,
    }))
}

/// The kinds a `MediaTypes=` list (`Video`, `Audio`, `Book`) names. Types
/// pharos stores none of match nothing (B153), not everything.
fn media_types_filter(raw: Option<&str>) -> KindFilter {
    let named: Vec<String> = raw
        .into_iter()
        .flat_map(|v| v.split(','))
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if named.is_empty() {
        return KindFilter::Unset;
    }
    // 004-books / FR-002 — the SECOND MediaType decision site (the first is in
    // `dto.rs`, the third in `search.rs`). Was `_ => "video"`, so a book on the
    // resume shelf reported itself as video and no reader would open it.
    // EXHAUSTIVE on purpose: a wildcard is how three copies of this decision
    // stayed out of sight until the R10 audit.
    let media_type_of = |kind: MediaKind| match kind {
        MediaKind::Audio => "audio",
        MediaKind::Book => "book",
        MediaKind::Movie | MediaKind::Episode => "video",
    };
    let kinds: Vec<MediaKind> = [
        MediaKind::Movie,
        MediaKind::Episode,
        MediaKind::Audio,
        MediaKind::Book,
    ]
    .into_iter()
    .filter(|k| named.iter().any(|t| t == media_type_of(*k)))
    .collect();
    if kinds.is_empty() {
        KindFilter::MatchesNothing
    } else {
        KindFilter::Kinds(kinds)
    }
}

/// Admin only, as in Jellyfin (`RequiresElevation`): it names every library
/// and its root path whatever the caller's `EnabledFolders` (B243, V186).
async fn virtual_folders(
    state: web::Data<AppState>,
    user: AuthUser,
) -> Result<impl Responder, actix_web::Error> {
    crate::api::jellyfin::admin::require_admin(&user)?;
    // LIB-C1 — one VirtualFolderInfoDto per real typed library, with its
    // root path as the single `Locations` entry and the per-kind
    // CollectionType. Item id = the stable library wire id so client URLs
    // survive. Falls back to synthesising one `mixed` folder per
    // configured `media_roots` entry, then to the legacy "All Media" stub
    // when neither is configured (keeps the wire shape jellyfin-web
    // accepts).
    // Snapshot the library rows into owned tuples so the AppState mutex guard
    // isn't held across the per-folder `.await`s below.
    let libraries: Vec<(String, String, &'static str, String)> = state
        .libraries()
        .iter()
        .map(|l| {
            (
                l.name.clone(),
                l.root_path.clone(),
                l.kind.collection_type(),
                l.wire_id.clone(),
            )
        })
        .collect();
    let mut folders: Vec<VirtualFolderInfoDto> = Vec::new();
    if !libraries.is_empty() {
        for (name, root, ctype, wire) in libraries.iter() {
            folders.push(virtual_folder_json(&state, name, root, ctype, wire).await);
        }
    } else if !state.media_roots.is_empty() {
        for root in state.media_roots.iter() {
            let name = root
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("Media")
                .to_string();
            let wire = library_id_for_root(root);
            folders.push(
                virtual_folder_json(&state, &name, &root.to_string_lossy(), "mixed", &wire).await,
            );
        }
    } else {
        folders.push(
            virtual_folder_json(
                &state,
                "All Media",
                "",
                "mixed",
                "00000000000000000000000000000000",
            )
            .await,
        );
    }
    Ok(crate::api::jellyfin::wire::json(&folders))
}

/// `VirtualFolderInfo` — mirrors the current emitted subset. `library_options`
/// stays a `serde_json::Value`: it's an operator-persisted blob merged with
/// arbitrary stored keys at runtime (see [`virtual_folder_json`]), not a
/// fixed wire shape.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct VirtualFolderInfoDto {
    name: String,
    locations: Vec<String>,
    collection_type: &'static str,
    item_id: String,
    library_options: serde_json::Value,
}

/// T69 — build one `VirtualFolderInfo` as JSON, overlaying the library's
/// persisted `LibraryOptions` (named_config key `libopts:{wire}`) on the
/// shaped defaults and appending any operator-added extra `Locations`
/// (`libpaths:{wire}`) to the root path.
async fn virtual_folder_json(
    state: &AppState,
    name: &str,
    root_path: &str,
    collection_type: &'static str,
    wire_id: &str,
) -> VirtualFolderInfoDto {
    let mut library_options = default_library_options();
    if let Ok(Some(raw)) = state
        .stores
        .load_named_config(&format!("libopts:{wire_id}"))
        .await
    {
        if let (Some(base), Ok(serde_json::Value::Object(stored))) = (
            library_options.as_object_mut(),
            serde_json::from_str::<serde_json::Value>(&raw),
        ) {
            for (k, v) in stored {
                base.insert(k, v);
            }
        }
    }
    let mut locations: Vec<String> = Vec::new();
    if !root_path.is_empty() {
        locations.push(root_path.to_string());
    }
    locations.extend(library_extra_paths(state, wire_id).await);
    VirtualFolderInfoDto {
        name: name.to_string(),
        locations,
        collection_type,
        item_id: wire_id.to_string(),
        library_options,
    }
}

/// The extra media paths an operator added to a library beyond its root
/// (`POST /Library/VirtualFolders/Paths`), stored as a JSON array under
/// `libpaths:{wire}`. Empty when none / on any parse error.
async fn library_extra_paths(state: &AppState, wire_id: &str) -> Vec<String> {
    match state
        .stores
        .load_named_config(&format!("libpaths:{wire_id}"))
        .await
    {
        Ok(Some(raw)) => serde_json::from_str::<Vec<String>>(&raw).unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// A shaped default `LibraryOptions` object — the fields jellyfin-web's
/// library-settings form reads. Persisted overrides overlay this, so it is
/// serialized to a Value; typed per B78/V38 (faithful-partial).
fn default_library_options() -> serde_json::Value {
    serde_json::to_value(LibraryOptionsDefaultDto {
        enabled: true,
        enable_photos: true,
        enable_realtime_monitor: false,
        enable_chapter_image_extraction: false,
        extract_chapter_images_during_library_scan: false,
        enable_internet_providers: false,
        save_local_metadata: false,
        preferred_metadata_language: "en",
        metadata_country_code: "US",
        season_zero_display_name: "Specials",
        automatically_add_to_collection: false,
        metadata_savers: Vec::new(),
        disabled_local_metadata_readers: Vec::new(),
        local_metadata_reader_order: vec!["Nfo"],
        type_options: Vec::new(),
        path_infos: Vec::new(),
    })
    .unwrap_or_default()
}

/// Faithful-partial `LibraryOptions` default (V38).
#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct LibraryOptionsDefaultDto {
    enabled: bool,
    enable_photos: bool,
    enable_realtime_monitor: bool,
    enable_chapter_image_extraction: bool,
    extract_chapter_images_during_library_scan: bool,
    enable_internet_providers: bool,
    save_local_metadata: bool,
    preferred_metadata_language: &'static str,
    metadata_country_code: &'static str,
    season_zero_display_name: &'static str,
    automatically_add_to_collection: bool,
    metadata_savers: Vec<serde_json::Value>,
    disabled_local_metadata_readers: Vec<serde_json::Value>,
    local_metadata_reader_order: Vec<&'static str>,
    type_options: Vec<serde_json::Value>,
    path_infos: Vec<serde_json::Value>,
}

/// `POST /Library/VirtualFolders` — the dashboard "Add Media Library" wizard.
/// jellyfin-web sends `?name=&collectionType=&refreshLibrary=` with the path in
/// the body (`LibraryOptions.PathInfos[].Path`); some flows also pass `?paths=`.
/// We create one typed library per path (the store keys a library by its root
/// path), reload the runtime set, backfill `library_id` on the already-scanned
/// items under that path, and — only when the path is not already under a
/// configured media root — kick a background scan to import fresh content.
#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "snake_case", default)]
struct AddVirtualFolderQuery {
    name: Option<String>,
    collection_type: Option<String>,
    /// `?paths=` (repeatable in Jellyfin; actix hands us the last, so the body
    /// is the primary source). A single `?path=` is also accepted.
    path: Option<String>,
    #[allow(dead_code)]
    refresh_library: Option<bool>,
}

async fn add_virtual_folder(
    state: web::Data<AppState>,
    user: AuthUser,
    q: CiQuery<AddVirtualFolderQuery>,
    body: Option<web::Json<serde_json::Value>>,
) -> Result<impl Responder, actix_web::Error> {
    crate::api::jellyfin::admin::require_admin(&user)?;
    use pharos_core::LibraryStore;

    // The raw LibraryOptions object from the body — persisted per library
    // (T69) so EnablePhotos / PreferredMetadataLanguage / fetcher order etc.
    // round-trip, instead of being dropped down to just the path.
    let body_val = body.map(|b| b.into_inner());
    let library_options_blob = body_val
        .as_ref()
        .and_then(|v| v.get("LibraryOptions"))
        .cloned();
    // Gather the paths: body PathInfos first, then a `?path=` fallback.
    let mut paths: Vec<String> = library_options_blob
        .as_ref()
        .and_then(|lo| lo.get("PathInfos"))
        .and_then(|pi| pi.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|p| p.get("Path").and_then(|v| v.as_str()))
                .map(str::to_string)
                .filter(|p| !p.trim().is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if paths.is_empty() {
        if let Some(p) = q.path.as_deref() {
            if !p.trim().is_empty() {
                paths.push(p.to_string());
            }
        }
    }
    if paths.is_empty() {
        return Err(error::ErrorBadRequest(
            "no library path supplied (LibraryOptions.PathInfos[].Path)",
        ));
    }

    let kind = pharos_core::LibraryKind::parse(q.collection_type.as_deref().unwrap_or("mixed"));

    for (i, path) in paths.iter().enumerate() {
        let root = std::path::PathBuf::from(path);
        // One library per path — name the extras after the folder so they
        // stay distinct rows (the store keys on root_path anyway).
        let name = match (&q.name, i) {
            (Some(n), 0) => n.clone(),
            (Some(n), _) => format!(
                "{n} ({})",
                root.file_name().and_then(|s| s.to_str()).unwrap_or("extra")
            ),
            (None, _) => root
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("Media")
                .to_string(),
        };
        let wire_id = library_id_for_root(&root);
        state
            .stores
            .upsert_library(&name, path, kind, &wire_id)
            .await
            .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
        // T69 — persist the LibraryOptions blob (minus PathInfos, which are the
        // Locations, tracked separately) so it round-trips on the GET.
        if let Some(mut lo) = library_options_blob.clone() {
            if let Some(obj) = lo.as_object_mut() {
                obj.remove("PathInfos");
            }
            let _ = state
                .stores
                .set_named_config(&format!("libopts:{wire_id}"), &lo.to_string())
                .await;
        }
    }

    // Stamp library_id on items already indexed under the new path(s), then
    // publish the reloaded set so the views/virtualfolders reflect it now.
    reload_libraries_and_backfill(&state).await?;

    // Kick a background scan for any path that isn't already under a scanned
    // media root (paths under an existing root are already indexed → backfill
    // above is enough; avoid a redundant full walk).
    let new_roots: Vec<std::path::PathBuf> = paths
        .iter()
        .map(std::path::PathBuf::from)
        .filter(|p| !state.media_roots.iter().any(|r| p.starts_with(r)))
        .collect();
    if !new_roots.is_empty() {
        spawn_scan(state.clone().into_inner(), new_roots, false);
    }

    // Echo the created folder set back (jellyfin-web ignores the body but
    // expects 2xx). 204 keeps it simple.
    Ok(HttpResponse::NoContent().finish())
}

/// `DELETE /Library/VirtualFolders?name=<display name>` — drop a library by
/// its display name. The items stay indexed (they still live under a media
/// root); only the typed grouping is removed.
#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "snake_case", default)]
struct RemoveVirtualFolderQuery {
    name: Option<String>,
}

async fn remove_virtual_folder(
    state: web::Data<AppState>,
    user: AuthUser,
    q: CiQuery<RemoveVirtualFolderQuery>,
) -> Result<impl Responder, actix_web::Error> {
    crate::api::jellyfin::admin::require_admin(&user)?;
    use pharos_core::LibraryStore;
    let Some(name) = q.name.as_deref().filter(|n| !n.trim().is_empty()) else {
        return Err(error::ErrorBadRequest("missing ?name="));
    };
    // Resolve the root_path from the current set, then delete by root.
    let root = state
        .libraries()
        .iter()
        .find(|l| l.name == name)
        .map(|l| l.root_path.clone());
    let Some(root) = root else {
        return Err(error::ErrorNotFound("no such library"));
    };
    state
        .stores
        .delete_library(&root)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    // 008 — the rows are gone, so nothing will ever ask for the bytes fetched
    // against their locators again. Left behind they still occupy the source
    // cache's budget and get evicted only once they have pushed out something
    // live. Done after the delete rather than before: a failed delete must not
    // cost a warm cache.
    if let Some(remote) = &state.remote {
        remote.forget_all().await;
    }
    reload_libraries_and_backfill(&state).await?;
    Ok(HttpResponse::NoContent().finish())
}

/// `POST /Items/{id}/Refresh` — the metadata-editor "Refresh" button + the
/// context-menu "Refresh metadata". jellyfin-web re-fetches from providers;
/// jellyfin-web's `Items/{id}/Refresh` query. The two knobs that decide whether
/// a whole-library "Scan Library" does a fast incremental pass or a full
/// re-probe: the default "Scan" mode sends `MetadataRefreshMode=Default` +
/// `ReplaceAllMetadata=false` (pick up new/changed files only); "Replace all
/// metadata" sends `FullRefresh` + `true` (re-probe every file). Keys are
/// case-normalised by [`CiQuery`], so snake_case fields bind every casing.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case", default)]
struct RefreshItemQuery {
    metadata_refresh_mode: Option<String>,
    replace_all_metadata: Option<bool>,
}

impl RefreshItemQuery {
    /// A full re-probe (bypass the incremental `(mtime,size)` skip) only when
    /// the client explicitly asked to replace all metadata / do a FullRefresh.
    fn force(&self) -> bool {
        self.replace_all_metadata.unwrap_or(false)
            || self
                .metadata_refresh_mode
                .as_deref()
                .is_some_and(|m| m.eq_ignore_ascii_case("FullRefresh"))
    }
}

/// pharos has no online providers, so a refresh = re-PROBE the item's file(s)
/// so a changed file, a new file, or a probe-schema bump is picked up, plus a
/// re-read of NFO/sidecars. A whole-library scan honours the client's refresh
/// mode (incremental by default; full re-probe only on "replace all"); a single
/// media item always force-re-probes its one file. Kicks a background scan and
/// returns 204.
async fn refresh_item(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
    q: CiQuery<RefreshItemQuery>,
) -> Result<impl Responder, actix_web::Error> {
    crate::api::jellyfin::admin::require_admin(&user)?;
    use pharos_core::MediaStore;
    let raw = path.into_inner();

    // Case 1 — the id names a LIBRARY. jellyfin-web's per-library "Scan Library"
    // button posts here with the library's ItemId, which is a synth wire id
    // (`WireId::real()` → None). The old code parsed it as a media id, so it
    // 400'd and NO scan ran — the reported "scan does nothing" symptom. Resolve
    // it to the library's root and force-scan just that root, streaming
    // RefreshProgress keyed by the library id so its card indicator fills.
    if let Some(root) = library_root_for_wire_id(&state, &raw) {
        let force = q.force();
        tracing::info!(library = %raw, root = %root.display(), force, "library refresh requested");
        spawn_scan_tracked(state.into_inner(), vec![root], force, Some(raw));
        return Ok(HttpResponse::NoContent().finish());
    }

    // Case 2 — a real media item id: re-probe its parent directory (force). The
    // walk skips unchanged siblings quickly; only the target (and any genuinely
    // changed sibling) is re-read.
    let id: u64 = pharos_jellyfin_api::dto::parse_item_id(&raw)
        .ok_or_else(|| error::ErrorBadRequest("invalid id"))?;
    let item = state.stores.get(id).await.map_err(|e| match e {
        pharos_core::DomainError::NotFound(_) => error::ErrorNotFound("not found"),
        other => error::ErrorInternalServerError(other.to_string()),
    })?;
    let Some(dir) = item.path.parent().map(std::path::Path::to_path_buf) else {
        return Err(error::ErrorInternalServerError("item has no parent dir"));
    };
    tracing::info!(media.id = id, dir = %dir.display(), "item refresh requested");
    spawn_scan_tracked(state.into_inner(), vec![dir], true, Some(raw));
    Ok(HttpResponse::NoContent().finish())
}

/// Resolve a library's root directory from an incoming wire id, canonicalising
/// both sides (the kotlin/web clients may send a dashed synth id — B82/B92) so
/// the match holds regardless of dashes/casing. `None` when no library carries
/// that id (the caller then treats the id as a media item).
fn library_root_for_wire_id(state: &AppState, raw: &str) -> Option<std::path::PathBuf> {
    let wanted = canonical_wire_id(raw).to_ascii_lowercase();
    state
        .libraries()
        .iter()
        .find(|l| canonical_wire_id(&l.wire_id).to_ascii_lowercase() == wanted)
        .map(|l| std::path::PathBuf::from(&l.root_path))
}

/// Resolve a library's `wire_id` from its display name against the current set.
fn wire_id_for_library_name(state: &AppState, name: &str) -> Option<String> {
    state
        .libraries()
        .iter()
        .find(|l| l.name == name)
        .map(|l| l.wire_id.clone())
}

/// `POST /Library/VirtualFolders/LibraryOptions` (T69) — persist a library's
/// full `LibraryOptions` blob (keyed by its `Id`/wire id) so the settings
/// round-trip on the next GET. Body: `{ Id, LibraryOptions }`.
async fn update_virtual_folder_options(
    state: web::Data<AppState>,
    user: AuthUser,
    body: web::Json<serde_json::Value>,
) -> Result<impl Responder, actix_web::Error> {
    crate::api::jellyfin::admin::require_admin(&user)?;
    let v = body.into_inner();
    let id = v
        .get("Id")
        .and_then(|i| i.as_str())
        .ok_or_else(|| error::ErrorBadRequest("missing Id"))?;
    let mut opts = v
        .get("LibraryOptions")
        .cloned()
        .unwrap_or(serde_json::json!({}));
    if let Some(obj) = opts.as_object_mut() {
        obj.remove("PathInfos"); // Locations are tracked separately.
    }
    state
        .stores
        .set_named_config(&format!("libopts:{id}"), &opts.to_string())
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    Ok(HttpResponse::NoContent().finish())
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "snake_case", default)]
struct RenameVirtualFolderQuery {
    id: Option<String>,
    new_name: Option<String>,
}

/// `POST /Library/VirtualFolders/Name?id=&newName=` (T69) — rename a library
/// in place (wire id + path unchanged, so item URLs survive).
async fn rename_virtual_folder(
    state: web::Data<AppState>,
    user: AuthUser,
    q: CiQuery<RenameVirtualFolderQuery>,
) -> Result<impl Responder, actix_web::Error> {
    crate::api::jellyfin::admin::require_admin(&user)?;
    let id =
        q.id.as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| error::ErrorBadRequest("missing id"))?;
    let new_name = q
        .new_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| error::ErrorBadRequest("missing newName"))?;
    let updated = state
        .stores
        .rename_library(id, new_name)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    if updated == 0 {
        return Err(error::ErrorNotFound("no such library"));
    }
    reload_libraries_and_backfill(&state).await?;
    Ok(HttpResponse::NoContent().finish())
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct MediaPathBody {
    name: String,
    path_info: PathInfoValue,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct PathInfoValue {
    path: String,
}

/// `POST /Library/VirtualFolders/Paths` (T69) — add an extra media path to a
/// library (appears in `Locations`). Stored under `libpaths:{wire}`.
///
/// NOTE: pharos models a library by a single root path in the store, so the
/// extra path is recorded + surfaced for the UI but is NOT independently
/// scanned as its own root yet (multi-root libraries are a separate change);
/// files placed under it are picked up if it's within an existing media root.
async fn add_media_path(
    state: web::Data<AppState>,
    user: AuthUser,
    body: web::Json<MediaPathBody>,
) -> Result<impl Responder, actix_web::Error> {
    crate::api::jellyfin::admin::require_admin(&user)?;
    let body = body.into_inner();
    let path = body.path_info.path.trim().to_string();
    if body.name.trim().is_empty() || path.is_empty() {
        return Err(error::ErrorBadRequest("Name and PathInfo.Path required"));
    }
    let Some(wire_id) = wire_id_for_library_name(&state, body.name.trim()) else {
        return Err(error::ErrorNotFound("no such library"));
    };
    let mut paths = library_extra_paths(&state, &wire_id).await;
    if !paths.contains(&path) {
        paths.push(path);
    }
    let json = serde_json::to_string(&paths).unwrap_or_else(|_| "[]".to_string());
    state
        .stores
        .set_named_config(&format!("libpaths:{wire_id}"), &json)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    Ok(HttpResponse::NoContent().finish())
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "snake_case", default)]
struct RemoveMediaPathQuery {
    name: Option<String>,
    path: Option<String>,
}

/// `DELETE /Library/VirtualFolders/Paths?name=&path=` (T69) — remove an
/// operator-added extra media path from a library.
async fn remove_media_path(
    state: web::Data<AppState>,
    user: AuthUser,
    q: CiQuery<RemoveMediaPathQuery>,
) -> Result<impl Responder, actix_web::Error> {
    crate::api::jellyfin::admin::require_admin(&user)?;
    let name = q
        .name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| error::ErrorBadRequest("missing name"))?;
    let path = q
        .path
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| error::ErrorBadRequest("missing path"))?;
    let Some(wire_id) = wire_id_for_library_name(&state, name) else {
        return Err(error::ErrorNotFound("no such library"));
    };
    let mut paths = library_extra_paths(&state, &wire_id).await;
    paths.retain(|p| p != path);
    let json = serde_json::to_string(&paths).unwrap_or_else(|_| "[]".to_string());
    state
        .stores
        .set_named_config(&format!("libpaths:{wire_id}"), &json)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    Ok(HttpResponse::NoContent().finish())
}

/// One `MetadataSavers`/`MetadataReaders` entry.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct MetadataPluginInfoDto {
    name: &'static str,
    default_enabled: bool,
}

/// One `LibraryTypeOptions` entry — mirrors the current emitted subset.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct LibraryTypeOptionsDto {
    #[serde(rename = "Type")]
    type_: &'static str,
    metadata_fetchers: &'static [()],
    metadata_fetcher_order: &'static [()],
    image_fetchers: &'static [()],
    image_fetcher_order: &'static [()],
    supported_image_types: &'static [&'static str],
    default_image_options: &'static [()],
}

const LIBRARY_SUPPORTED_IMAGE_TYPES: &[&str] = &["Primary", "Backdrop", "Logo", "Thumb", "Banner"];

fn library_type_option(t: ItemType) -> LibraryTypeOptionsDto {
    LibraryTypeOptionsDto {
        type_: t.as_wire(),
        metadata_fetchers: &[],
        metadata_fetcher_order: &[],
        image_fetchers: &[],
        image_fetcher_order: &[],
        supported_image_types: LIBRARY_SUPPORTED_IMAGE_TYPES,
        default_image_options: &[],
    }
}

/// `LibraryOptionsResultDto` — mirrors the current emitted subset.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct LibraryOptionsResultDto {
    metadata_savers: &'static [MetadataPluginInfoDto],
    metadata_readers: &'static [MetadataPluginInfoDto],
    subtitle_fetchers: &'static [()],
    type_options: Vec<LibraryTypeOptionsDto>,
}

const LIBRARY_METADATA_SAVERS: &[MetadataPluginInfoDto] = &[MetadataPluginInfoDto {
    name: "Nfo",
    default_enabled: false,
}];

const LIBRARY_METADATA_READERS: &[MetadataPluginInfoDto] = &[MetadataPluginInfoDto {
    name: "Nfo",
    default_enabled: true,
}];

/// `GET /Libraries/AvailableOptions` (T69) — the fetcher / saver / per-type
/// catalogue jellyfin-web's library-settings form populates its dropdowns
/// from. pharos ships no ONLINE metadata/image providers (it reads local NFO +
/// sidecar art), so the fetcher lists are empty; the shape is complete so the
/// form renders. `Nfo` is advertised as the local metadata reader/saver.
async fn libraries_available_options(_user: AuthUser) -> impl Responder {
    let result = LibraryOptionsResultDto {
        metadata_savers: LIBRARY_METADATA_SAVERS,
        metadata_readers: LIBRARY_METADATA_READERS,
        subtitle_fetchers: &[],
        type_options: vec![
            library_type_option(ItemType::Movie),
            library_type_option(ItemType::Series),
            library_type_option(ItemType::Season),
            library_type_option(ItemType::Episode),
            library_type_option(ItemType::MusicAlbum),
            library_type_option(ItemType::MusicArtist),
        ],
    };
    crate::api::jellyfin::wire::json(&result)
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "snake_case", default)]
struct DirectoryContentsQuery {
    path: Option<String>,
    #[serde(default)]
    include_directories: bool,
    #[serde(default)]
    include_files: bool,
}

/// `FileSystemEntryInfo.Type` — mirrors the current emitted subset (only the
/// two variants the directory picker ever produces).
#[derive(Debug, serde::Serialize)]
enum FileSystemEntryTypeDto {
    Directory,
    File,
}

/// `FileSystemEntryInfo` — mirrors the current emitted subset.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct FileSystemEntryInfoDto {
    name: String,
    path: String,
    #[serde(rename = "Type")]
    type_: FileSystemEntryTypeDto,
}

/// `GET /Environment/DirectoryContents?path=&includeDirectories=` (T69) — the
/// server-side folder picker the add-library wizard uses. Lists the entries of
/// `path` (defaulting to `/`), filtered to directories and/or files. Admin
/// only (it browses the server filesystem, which is the point).
async fn environment_directory_contents(
    user: AuthUser,
    q: CiQuery<DirectoryContentsQuery>,
) -> Result<impl Responder, actix_web::Error> {
    crate::api::jellyfin::admin::require_admin(&user)?;
    let path = q.path.as_deref().filter(|p| !p.is_empty()).unwrap_or("/");
    // Default to directories when neither flag is set (the picker's usual mode).
    let want_dirs = q.include_directories || !q.include_files;
    let want_files = q.include_files;
    let mut out: Vec<FileSystemEntryInfoDto> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(path) {
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            let is_dir = ft.is_dir();
            if (is_dir && !want_dirs) || (!is_dir && !want_files) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue; // hide dotfiles from the picker
            }
            out.push(FileSystemEntryInfoDto {
                name,
                path: entry.path().to_string_lossy().into_owned(),
                type_: if is_dir {
                    FileSystemEntryTypeDto::Directory
                } else {
                    FileSystemEntryTypeDto::File
                },
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(crate::api::jellyfin::wire::json(&out))
}

/// Reload the typed-library set from the store into `AppState`, re-stamping
/// `media_items.library_id` by path-prefix, and broadcast a `LibraryChanged`
/// so connected clients refresh their view list.
async fn reload_libraries_and_backfill(state: &AppState) -> Result<(), actix_web::Error> {
    use pharos_core::LibraryStore;
    state
        .stores
        .backfill_library_ids()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let libraries = state
        .stores
        .libraries()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    state.set_libraries(libraries);
    state.notify_library_changed();
    Ok(())
}

/// Spawn a background incremental scan of `roots` on the actix runtime, mirroring
/// `/Library/Refresh`. Returns immediately; the `LibraryChanged` broadcast on
/// completion lets connected clients invalidate their caches.
/// Spawn a background scan that drives the Jellyfin `RefreshLibrary` scheduled
/// task: it reports live percent into [`AppState::scan_tasks`] — so `GET
/// /ScheduledTasks` and the `ScheduledTasksInfo` socket push animate a progress
/// bar — and, when `refresh_item_id` is set (a per-library "Scan Library"),
/// fans `RefreshProgress` frames keyed by that library's item id so the legacy
/// library-card indicator fills too.
///
/// One library scan runs at a time (B100). If a scan is already running, this
/// does NOT spawn a second concurrent scan — it coalesces the request into a
/// single pending re-run over the requested roots (`force` OR'd per root) that
/// fires once the current scan finishes. Stacked concurrent scans re-probing
/// the whole catalog over NFS I/O-starved the single node and stalled the
/// control plane during the B98 recovery. `start_or_mark_pending` hands back the run's cancel flag; a
/// `DELETE /ScheduledTasks/Running/{id}` sets it and the root loop stops after
/// the current root (the finest cancellation granularity the scanner exposes).
/// A cancelled run does not fire its coalesced re-run.
pub(crate) fn spawn_scan_tracked(
    state: std::sync::Arc<AppState>,
    roots: Vec<std::path::PathBuf>,
    force: bool,
    refresh_item_id: Option<String>,
) {
    use std::sync::atomic::{AtomicU64, Ordering};
    // Acquire the single scan slot. `None` → a scan is already running and this
    // request was folded into one pending re-run; there is nothing to spawn.
    let Some(initial_cancel) = state.scan_tasks.start_or_mark_pending(
        crate::scan_tasks::TASK_REFRESH_LIBRARY,
        &roots,
        force,
    ) else {
        tracing::info!(
            roots = ?roots,
            force,
            "scan: already running — coalesced into one pending re-run (B100)"
        );
        return;
    };
    actix_web::rt::spawn(async move {
        use pharos_core::LibraryStore;
        // Overall percent folds each per-root fraction across all roots, so a
        // multi-root "Scan All" advances 0→100 once, not once per root. Held in
        // an atomic because a coalesced re-run may cover a different root count
        // than the first pass.
        let num_roots = std::sync::Arc::new(AtomicU64::new(roots.len().max(1) as u64));
        let completed_roots = std::sync::Arc::new(AtomicU64::new(0));
        // The scanner reports per probe; a frame goes out only when the whole
        // percent moves, so a scan sends at most about 100 per pass.
        let last_sent = std::sync::Arc::new(AtomicU64::new(u64::MAX));
        // The scanner checks the cancel flag mid-root (per group + per probe) so
        // DELETE /ScheduledTasks/Running stops a scan promptly, not just between
        // roots.
        let sink: pharos_scanner::ProgressSink = {
            let st = state.clone();
            let item_id = refresh_item_id.clone();
            let done = completed_roots.clone();
            let total = num_roots.clone();
            let last_sent = last_sent.clone();
            std::sync::Arc::new(move |p: pharos_scanner::ScanProgress| {
                let n = total.load(Ordering::Relaxed).max(1) as f64;
                let overall = ((done.load(Ordering::Relaxed) as f64) * 100.0 + p.percent()) / n;
                st.scan_tasks
                    .set_progress(crate::scan_tasks::TASK_REFRESH_LIBRARY, overall);
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let whole = overall.clamp(0.0, 100.0) as u64;
                if last_sent.swap(whole, Ordering::Relaxed) == whole {
                    return;
                }
                st.notify_scan_progress(overall, None);
                if let Some(id) = &item_id {
                    st.notify_refresh_progress(id, overall);
                }
            })
        };

        // First pass scans the requested roots; a coalesced re-run scans the
        // roots its requests asked for, each forced only if one of them asked
        // (B429, V367). Widening it to every root with `force` turned a
        // queued one-folder item refresh into a forced whole-library re-probe.
        let mut pass_roots: Vec<crate::scan_tasks::QueuedRoot> =
            roots.into_iter().map(|r| (r, force)).collect();
        let mut cancel_flag = initial_cancel;
        loop {
            let plan = crate::scan_tasks::plan_pass(&pass_roots);
            let planned = plan.iter().map(|(_, g)| g.len()).sum::<usize>();
            num_roots.store(planned.max(1) as u64, Ordering::Relaxed);
            completed_roots.store(0, Ordering::Relaxed);
            // Each pass, a coalesced re-run too, says it is running before it
            // walks: the last pass's end line must not stand while the next
            // one plans its files.
            last_sent.store(0, Ordering::Relaxed);
            state.notify_scan_progress(0.0, None);
            let mut added: Vec<pharos_core::MediaId> = Vec::new();
            let mut removed: Vec<pharos_core::MediaId> = Vec::new();
            let mut cancelled = false;
            let mut tally = crate::scan_tasks::ScanTally {
                roots: planned,
                ..Default::default()
            };
            let pass_started = std::time::Instant::now();
            'groups: for (force, group) in plan {
                // Mirror `main::scan`'s prober selection: the `ffmpeg-lib` build
                // probes in-process via the resident libav worker (the distroless
                // OCI image ships no `ffprobe` binary); the spawn build keeps
                // `FfmpegProber`. `force` bypasses the incremental `(mtime,size)`
                // skip. Every probe read draws through the shared I/O gate the
                // server shrinks during live playback, so the re-scan paces down to
                // a trickle while streaming instead of saturating shared storage.
                #[cfg(all(unix, feature = "ffmpeg-lib"))]
                let scanner = pharos_scanner::FsScanner::new(
                    pharos_scanner::LibavProber::with_discovered_bin(),
                )
                .with_rate_limit_ms(state.scan_rate_limit_ms)
                .with_probe_concurrency_opt(state.scan_probe_concurrency)
                .with_io_gate(state.bg_io.clone())
                .with_series_identity_repair(state.series_identity_repair)
                .with_course_roots(state.course_roots())
                .with_force(force)
                .with_progress(sink.clone())
                .with_cancel(cancel_flag.clone());
                #[cfg(not(all(unix, feature = "ffmpeg-lib")))]
                let scanner = pharos_scanner::FsScanner::new(pharos_scanner::FfmpegProber::new())
                    .with_rate_limit_ms(state.scan_rate_limit_ms)
                    .with_probe_concurrency_opt(state.scan_probe_concurrency)
                    .with_io_gate(state.bg_io.clone())
                    .with_series_identity_repair(state.series_identity_repair)
                    .with_course_roots(state.course_roots())
                    .with_force(force)
                    .with_progress(sink.clone())
                    .with_cancel(cancel_flag.clone());
                for root in &group {
                    if cancel_flag.load(Ordering::SeqCst) {
                        cancelled = true;
                        tracing::info!("scan: cancellation requested; stopping between roots");
                        break 'groups;
                    }
                    match scanner.scan_into(root, &state.stores).await {
                        Ok(outcome) => {
                            tracing::info!(
                                root = %root.display(),
                                force,
                                added = outcome.added.len(),
                                updated = outcome.updated.len(),
                                removed = outcome.removed.len(),
                                skipped = outcome.skipped,
                                walk_errors = outcome.walk_errors,
                                sweep_error = outcome.sweep_error.as_deref().unwrap_or(""),
                                finish_error = outcome.finish_error.as_deref().unwrap_or(""),
                                "scan: root scanned"
                            );
                            tally.count_root(&outcome);
                            added.extend(outcome.added.iter().copied());
                            added.extend(outcome.updated.iter().copied());
                            removed.extend(outcome.removed.iter().copied());
                        }
                        Err(e) => {
                            tally.failed_roots += 1;
                            tracing::warn!(root = %root.display(), force, error = %e, "scan: root scan failed")
                        }
                    }
                    completed_roots.fetch_add(1, Ordering::Relaxed);
                }
            }
            if let Err(e) = state.stores.backfill_library_ids().await {
                tracing::warn!(error = %e, "scan: post-scan library-id backfill failed");
            }
            // Reload the runtime set so newly-scanned items resolve under the lib.
            if let Ok(libs) = state.stores.libraries().await {
                state.set_libraries(libs);
            }
            state.notify_library_delta(&added, &removed);
            let outcome = tally.outcome(cancelled);
            crate::scan_tasks::record_scan_end(&tally, outcome, pass_started.elapsed());
            state.notify_scan_progress(100.0, Some((outcome, tally)));

            let status = outcome.completion_status();
            match state
                .scan_tasks
                .finish_or_rerun(crate::scan_tasks::TASK_REFRESH_LIBRARY, status)
            {
                // A request arrived mid-scan: run exactly one coalesced re-run
                // over the roots those requests named, keeping the shared task
                // bar Running the whole time (no Idle gap a concurrent start
                // could exploit).
                Some((next_cancel, next_roots)) => {
                    tracing::info!(
                        roots = ?next_roots,
                        forced = next_roots.iter().filter(|(_, f)| *f).count(),
                        "scan: running one coalesced re-run over the queued roots (B100)"
                    );
                    cancel_flag = next_cancel;
                    pass_roots = next_roots;
                }
                None => {
                    // A terminal RefreshProgress so a per-library card settles at
                    // 100% instead of freezing on the last mid-scan frame.
                    if let Some(id) = &refresh_item_id {
                        state.notify_refresh_progress(id, 100.0);
                    }
                    break;
                }
            }
        }
    });
}

/// Back-compat entry point for scans with no per-item progress target: the
/// add-library wizard and the legacy `POST /Library/Refresh`. Delegates to
/// [`spawn_scan_tracked`] so these still animate the `RefreshLibrary` task bar.
pub(crate) fn spawn_scan(
    state: std::sync::Arc<AppState>,
    roots: Vec<std::path::PathBuf>,
    force: bool,
) {
    spawn_scan_tracked(state, roots, force, None);
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod remote_ip_tests {
    use super::{ip_is_remote, parse_client_ip};

    fn remote(s: &str) -> bool {
        ip_is_remote(&parse_client_ip(s).expect("parses"))
    }

    #[test]
    fn public_addresses_are_remote() {
        // The Lace incident's real client IP.
        assert!(remote("62.169.136.4"));
        assert!(remote("8.8.8.8"));
        assert!(remote("2606:4700:4700::1111"));
        // host:port and bracketed-v6:port forms parse too.
        assert!(remote("62.169.136.4:54321"));
        assert!(remote("[2606:4700:4700::1111]:443"));
    }

    #[test]
    fn private_and_local_addresses_are_not_remote() {
        for s in [
            "127.0.0.1",       // loopback
            "10.42.0.83",      // RFC1918 (the pod network)
            "192.168.1.46",    // RFC1918
            "172.16.5.9",      // RFC1918
            "169.254.10.1",    // link-local
            "100.100.20.30",   // CGNAT / Tailscale — treated as LAN-speed
            "::1",             // v6 loopback
            "fd00::1",         // v6 unique-local
            "fe80::1",         // v6 link-local
            "::ffff:10.0.0.5", // v4-mapped private
        ] {
            assert!(!remote(s), "{s} must be treated as local");
        }
    }
}

#[cfg(test)]
mod audio_index_url_tests {
    use crate::services::playback::{ensure_audio_index_param, resolve_audio_pick};

    #[test]
    fn audio_pick_priority_is_explicit_then_remembered_then_rule() {
        // The source string is the ODD decision log's reason field; its
        // priority order is the contract. An explicit client choice wins over
        // everything; a remembered choice wins over the rule; the rule is the
        // fallback and carries through `None` (no audio) unchanged.
        assert_eq!(
            resolve_audio_pick(Some(4), Some(2), Some(1)),
            (Some(4), "explicit")
        );
        assert_eq!(
            resolve_audio_pick(None, Some(2), Some(1)),
            (Some(2), "remembered")
        );
        assert_eq!(resolve_audio_pick(None, None, Some(1)), (Some(1), "rule"));
        assert_eq!(resolve_audio_pick(None, None, None), (None, "rule"));
    }

    #[test]
    fn appends_server_selected_index_when_url_has_none() {
        // Film AL: three Ukrainian tracks then English at absolute index 4. The
        // server selects 4, but the initial URL carried no AudioStreamIndex, so
        // the audio rendition played the container default (Ukrainian). The
        // pick must ride the URL.
        let url = Some("/videos/9/master.m3u8?PlaySessionId=abc&renditions=h264".to_string());
        assert_eq!(
            ensure_audio_index_param(url, Some(4)).as_deref(),
            Some("/videos/9/master.m3u8?PlaySessionId=abc&renditions=h264&AudioStreamIndex=4")
        );
    }

    #[test]
    fn leaves_url_untouched_when_it_already_names_a_track() {
        // A manual switch already put AudioStreamIndex on the URL via
        // stream_selection — the append must be idempotent, not double it.
        let url = Some("/videos/9/master.m3u8?AudioStreamIndex=2".to_string());
        assert_eq!(
            ensure_audio_index_param(url.clone(), Some(4)),
            url,
            "must not append a second index"
        );
    }

    #[test]
    fn no_selection_or_no_url_is_a_noop() {
        let url = Some("/videos/9/master.m3u8?x=1".to_string());
        assert_eq!(ensure_audio_index_param(url.clone(), None), url);
        assert_eq!(ensure_audio_index_param(None, Some(4)), None);
    }
}

#[cfg(test)]
mod refresh_item_query_tests {
    use super::RefreshItemQuery;

    fn q(mode: Option<&str>, replace: Option<bool>) -> RefreshItemQuery {
        RefreshItemQuery {
            metadata_refresh_mode: mode.map(str::to_string),
            replace_all_metadata: replace,
        }
    }

    #[test]
    fn default_scan_is_incremental() {
        // jellyfin-web's default "Scan Library": Default + false → NOT a full
        // re-probe (fast; picks up only new/changed files).
        assert!(!q(Some("Default"), Some(false)).force());
        // Empty query (no knobs) also stays incremental.
        assert!(!q(None, None).force());
    }

    #[test]
    fn replace_all_or_full_refresh_forces() {
        assert!(
            q(Some("Default"), Some(true)).force(),
            "ReplaceAllMetadata=true"
        );
        assert!(
            q(Some("FullRefresh"), Some(false)).force(),
            "FullRefresh mode"
        );
        assert!(
            q(Some("fullrefresh"), None).force(),
            "mode is case-insensitive"
        );
    }
}

#[cfg(test)]
mod canonical_wire_id_tests {
    use super::canonical_wire_id;

    #[test]
    fn dashed_uuid_is_stripped_and_lowercased() {
        // The Android TV / kotlin-SDK shape (B82): dashed UUID → dashless
        // 32-hex, matching the wire_id pharos stores.
        assert_eq!(
            canonical_wire_id("6dcaebce-be81-6e0b-6dca-ebcebe816e0b"),
            "6dcaebcebe816e0b6dcaebcebe816e0b"
        );
        // Uppercase dashed → lowercase dashless.
        assert_eq!(
            canonical_wire_id("6DCAEBCE-BE81-6E0B-6DCA-EBCEBE816E0B"),
            "6dcaebcebe816e0b6dcaebcebe816e0b"
        );
        // The dashed all-media placeholder normalises to the dashless sentinel.
        assert_eq!(
            canonical_wire_id("00000000-0000-0000-0000-000000000000"),
            "00000000000000000000000000000000"
        );
    }

    #[test]
    fn non_dashed_shapes_pass_through_untouched() {
        // jellyfin-web's dashless form — must NOT change (borrowed, not owned).
        for s in [
            "6dcaebcebe816e0b6dcaebcebe816e0b",   // dashless 32-hex
            "00000000000000000000000000000000",   // all-media placeholder
            "deadbeefdeadbeefdeadbeefdeadbeef",   // unknown dashless id
            "12345",                              // legacy decimal id
            "not-a-uuid-but-has-some-dashes-xx",  // wrong length / non-hex
            "gggggggg-gggg-gggg-gggg-gggggggggg", // 36 chars, dashes right, non-hex
        ] {
            assert_eq!(canonical_wire_id(s), s, "{s} must be untouched");
            assert!(
                matches!(canonical_wire_id(s), std::borrow::Cow::Borrowed(_)),
                "{s} must not allocate"
            );
        }
    }
}

#[cfg(test)]
mod similarity_score_tests {
    use super::similarity_score;
    use pharos_core::{MediaItem, MediaKind};

    fn movie(id: u64, path: &str, genre: Option<&str>) -> MediaItem {
        let mut it = MediaItem {
            id,
            path: path.into(),
            title: format!("m{id}"),
            kind: MediaKind::Movie,
            ..Default::default()
        };
        it.probe.genre = genre.map(str::to_string);
        it
    }

    #[test]
    fn same_kind_alone_does_not_qualify() {
        // B83 — "Film AQ" vs an AWS training clip: both Movie kind,
        // different folders, no shared genre. Must score 0 so it never appears
        // in "More Like This" (the `>0` gate in items_similar drops it).
        let filmaq = movie(1, "/media/Movies/Film AQ (1985)/filmaq.mkv", None);
        let aws = movie(2, "/media/Training/aws-intro/lesson1.mp4", None);
        assert_eq!(similarity_score(&filmaq, &aws), 0);
    }

    #[test]
    fn shared_genre_qualifies_and_beats_same_folder() {
        let filmaq = movie(1, "/media/Movies/filmaq.mkv", Some("Adventure"));
        let other = movie(2, "/media/Movies/goonies.mkv", Some("Adventure"));
        // genre(20) + same parent dir /media/Movies (15) + same-kind tiebreak(5).
        assert_eq!(similarity_score(&filmaq, &other), 40);
    }

    #[test]
    fn same_folder_alone_qualifies() {
        // Flat category layout, no genre metadata: co-located films still
        // cluster (folder 15 + kind tiebreak 5), unrelated folders do not.
        let a = movie(1, "/media/Movies/a.mkv", None);
        let b = movie(2, "/media/Movies/b.mkv", None);
        assert_eq!(similarity_score(&a, &b), 20);
        let training = movie(3, "/media/Training/x.mp4", None);
        assert_eq!(similarity_score(&a, &training), 0);
    }
}

#[cfg(test)]
mod alpha_picker_tests {
    use super::name_matches_letter;
    use super::resolve_episode_window;

    #[test]
    fn episode_window_paginates_by_start_index() {
        let ids: Vec<String> = (1..=23).map(|n| n.to_string()).collect();
        // Page 3 of a 23-item season: StartIndex=20, Limit=10 → eps 21,22,23.
        let w = resolve_episode_window(&ids, Some(20), None, Some(10));
        assert_eq!(w, 20..23, "StartIndex must skip, not return from the top");
        // First page.
        assert_eq!(resolve_episode_window(&ids, Some(0), None, Some(10)), 0..10);
        // No params → the whole list.
        assert_eq!(resolve_episode_window(&ids, None, None, None), 0..23);
        // StartIndex past the end → empty page, not a wrap.
        assert_eq!(
            resolve_episode_window(&ids, Some(100), None, Some(10)),
            23..23
        );
    }

    #[test]
    fn episode_window_start_item_id_wins_and_falls_back() {
        let ids: Vec<String> = (1..=23).map(|n| n.to_string()).collect();
        // StartItemId takes precedence over StartIndex and windows from that item.
        let w = resolve_episode_window(&ids, Some(0), Some("21"), Some(5));
        assert_eq!(w, 20..23);
        // Unknown id → fall back to the top (not an empty page).
        assert_eq!(
            resolve_episode_window(&ids, None, Some("nope"), Some(3)),
            0..3
        );
    }

    #[test]
    fn letter_prefix_is_case_insensitive_and_trims() {
        assert!(name_matches_letter("Alpha", "a"));
        assert!(name_matches_letter("alpha", "a"));
        assert!(name_matches_letter("  Alpha", "a")); // leading space trimmed
        assert!(!name_matches_letter("Show X", "a"));
        assert!(name_matches_letter("An Odd Traveller", "an"));
    }

    #[test]
    fn hash_bucket_matches_non_letters() {
        assert!(name_matches_letter("24", "#"));
        assert!(name_matches_letter("3%", "#"));
        assert!(name_matches_letter("[REC]", "#"));
        assert!(!name_matches_letter("Alpha", "#"));
    }
}

/// B87 — `SortBy=ParentIndexNumber,IndexNumber` is type-overloaded: season
/// then episode for EPISODES, disc then track for AUDIO tracks. The Android TV
/// kotlin SDK sends this exact token for a season's episode list; mapping it to
/// the audio disc/track columns (NULL for episodes) collapsed every episode to
/// the title/id tiebreak — episodes came back alphabetised, not in air order.
/// These guard that `build_media_query` picks the column family by kind/parent.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod episode_sort_tests {
    use super::{build_media_query, ListQuery, ParentResolution};
    use pharos_core::{ParentFilter, SortKey, UserId};

    fn list_query(json: serde_json::Value) -> ListQuery {
        serde_json::from_value(json).expect("valid ListQuery")
    }

    fn sort_keys(q: &ListQuery, parent: &ParentResolution) -> Vec<SortKey> {
        let mq = build_media_query(UserId::new(), &q.into(), parent, false);
        mq.sort.into_iter().map(|(k, _)| k).collect()
    }

    #[test]
    fn absent_limit_lists_every_item_not_a_default_page() {
        // jellyfin-web with "max items per page = 0" omits `Limit` entirely
        // (asking for the whole library). An absent Limit must map to NO SQL
        // LIMIT — real Jellyfin returns everything — not a silent 100-row cap
        // that stranded the Movies grid at "B". Regression for the 2026-07-23
        // pagination report.
        let q = list_query(serde_json::json!({ "include_item_types": "Movie" }));
        let mq = build_media_query(UserId::new(), &(&q).into(), &ParentResolution::All, false);
        assert_eq!(
            mq.limit, None,
            "an omitted Limit must be unlimited, not a default page cap"
        );
    }

    #[test]
    fn explicit_limit_is_honoured() {
        // A client that DOES page (page size 100) sends Limit — that must still
        // bound the SQL query, unchanged.
        let q = list_query(serde_json::json!({ "include_item_types": "Movie", "limit": 100 }));
        let mq = build_media_query(UserId::new(), &(&q).into(), &ParentResolution::All, false);
        assert_eq!(mq.limit, Some(100), "an explicit Limit must be honoured");
    }

    // The exact token the Android TV SDK sends for a season episode list.
    const EPISODE_SORTBY: &str = "ParentIndexNumber,IndexNumber,SortName";

    #[test]
    fn episode_sortby_uses_season_then_episode_when_kind_is_episode() {
        let q = list_query(serde_json::json!({
            "sort_by": EPISODE_SORTBY,
            "include_item_types": "Episode",
        }));
        let keys = sort_keys(&q, &ParentResolution::All);
        assert_eq!(
            &keys[..2],
            &[SortKey::SeasonNumber, SortKey::IndexNumber],
            "episodes must sort by (season, episode), not the audio disc/track columns: {keys:?}"
        );
        assert!(
            !keys.contains(&SortKey::DiscNumber) && !keys.contains(&SortKey::TrackNumber),
            "episode sort must not touch the audio disc/track columns: {keys:?}"
        );
    }

    #[test]
    fn episode_sortby_uses_season_then_episode_for_a_season_parent() {
        // `/Items?parentId=<seasonId>` resolves to a Season pivot even without
        // an explicit IncludeItemTypes — the parent alone must select episode
        // ordering.
        let q = list_query(serde_json::json!({ "sort_by": EPISODE_SORTBY }));
        let parent = ParentResolution::Filter(ParentFilter::Season {
            folder: None,
            name: "Buffy".into(),
            season: 2,
        });
        let keys = sort_keys(&q, &parent);
        assert_eq!(
            &keys[..2],
            &[SortKey::SeasonNumber, SortKey::IndexNumber],
            "a Season parent must order by (season, episode): {keys:?}"
        );
    }

    #[test]
    fn episode_no_sortby_defaults_to_season_then_episode_when_kind_is_episode() {
        // B99 — Google TV pages a season via
        // /Items?ParentId=<season>&IncludeItemTypes=Episode with NO SortBy.
        // The default must be episode order, not SortName (which alphabetises
        // by TITLE: Evangelion S1 came back E7 "A Human Work", E3 "A Transfer",
        // E18 "Ambivalence"…).
        let q = list_query(serde_json::json!({ "include_item_types": "Episode" }));
        let keys = sort_keys(&q, &ParentResolution::All);
        assert_eq!(
            &keys[..2],
            &[SortKey::SeasonNumber, SortKey::IndexNumber],
            "episode list with no SortBy must default to (season, episode): {keys:?}"
        );
    }

    #[test]
    fn episode_no_sortby_defaults_to_season_then_episode_for_a_season_parent() {
        // The bare /Items?ParentId=<seasonId> the client also uses — the Season
        // parent alone, with no SortBy, must still select episode ordering.
        let q = list_query(serde_json::json!({}));
        let parent = ParentResolution::Filter(ParentFilter::Season {
            folder: None,
            name: "Buffy".into(),
            season: 2,
        });
        let keys = sort_keys(&q, &parent);
        assert_eq!(
            &keys[..2],
            &[SortKey::SeasonNumber, SortKey::IndexNumber],
            "a Season parent with no SortBy must default to (season, episode): {keys:?}"
        );
    }

    #[test]
    fn non_episode_no_sortby_still_defaults_to_name() {
        // Regression: a plain library grid (movies) with no SortBy keeps
        // SortName — the episode-order default must not leak to other kinds.
        let q = list_query(serde_json::json!({ "include_item_types": "Movie" }));
        let keys = sort_keys(&q, &ParentResolution::All);
        assert_eq!(
            keys.first(),
            Some(&SortKey::SortName),
            "non-episode default must stay SortName: {keys:?}"
        );
    }

    #[test]
    fn track_order_still_uses_disc_then_track_for_audio() {
        // Regression guard: the SAME token in an album context must keep the
        // audio disc/track ordering.
        let q = list_query(serde_json::json!({
            "sort_by": EPISODE_SORTBY,
            "include_item_types": "Audio",
        }));
        let keys = sort_keys(
            &q,
            &ParentResolution::Filter(ParentFilter::Album {
                name: "Album".into(),
            }),
        );
        assert_eq!(
            &keys[..2],
            &[SortKey::DiscNumber, SortKey::TrackNumber],
            "audio tracks must keep (disc, track) ordering: {keys:?}"
        );
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod series_dto_tests {
    use super::series_dto;
    use pharos_core::{ProviderIds, SeriesInfo, SeriesMetadata};

    fn series() -> SeriesInfo {
        SeriesInfo {
            series_name: "Buffy".into(),
            season_number: Some(1),
            episode_number: Some(1),
            series_folder: Some("/tv/Buffy (1997)".into()),
            series_year: Some(1997),
            series_key: None,
        }
    }

    #[test]
    fn series_dto_folds_in_enriched_metadata() {
        let meta = SeriesMetadata {
            series_key: "/tv/Buffy (1997)".into(),
            series_name: "Buffy".into(),
            overview: Some("One girl in all the world.".into()),
            community_rating: Some(8.7),
            official_rating: Some("TV-14".into()),
            premiere_date: Some(867_715_200),
            genres: vec!["Drama".into(), "Fantasy".into()],
            provider_ids: ProviderIds {
                tvdb: Some("70327".into()),
                tmdb: Some("95".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let v = series_dto("srv", &series(), 7, 144, Some(&meta), None);
        assert_eq!(v["Overview"], "One girl in all the world.");
        assert!((v["CommunityRating"].as_f64().unwrap() - 8.7).abs() < 1e-4);
        assert_eq!(v["OfficialRating"], "TV-14");
        assert_eq!(v["Genres"], serde_json::json!(["Drama", "Fantasy"]));
        assert_eq!(v["ProviderIds"]["Tvdb"], "70327");
        assert_eq!(v["ProviderIds"]["Tmdb"], "95");
        // premiere_date is emitted as an ISO-8601 string (1997-07-01…).
        assert!(
            v["PremiereDate"]
                .as_str()
                .unwrap()
                .starts_with("1997-07-01"),
            "PremiereDate = {:?}",
            v["PremiereDate"]
        );
        // Still a Series folder tile with its counts intact.
        assert_eq!(v["Type"], "Series");
        assert_eq!(v["ChildCount"], 7);
        assert_eq!(v["RecursiveItemCount"], 144);
    }

    #[test]
    fn series_dto_without_metadata_is_the_bare_tile() {
        let v = series_dto("srv", &series(), 7, 144, None, None);
        // Enriched fields are omitted entirely (skip_serializing_if) so a
        // never-matched show renders exactly as before.
        assert!(v.get("Overview").is_none());
        assert!(v.get("CommunityRating").is_none());
        assert!(v.get("PremiereDate").is_none());
        assert_eq!(v["Genres"], serde_json::json!([]));
        assert_eq!(v["ProviderIds"], serde_json::json!({}));
        assert_eq!(v["Type"], "Series");
    }

    #[test]
    fn series_dto_names_its_library_as_parent() {
        let v = series_dto("srv", &series(), 7, 144, None, Some("lib1".into()));
        assert_eq!(v["ParentId"], "lib1");
    }
}

#[cfg(test)]
mod filed_artist_tests {
    use super::*;

    fn track(album_artist: Option<&str>, artist: Option<&str>) -> MediaItem {
        MediaItem {
            kind: MediaKind::Audio,
            probe: pharos_core::MediaProbe {
                album_artist: album_artist.map(Into::into),
                artist: artist.map(Into::into),
                ..pharos_core::MediaProbe::default()
            },
            ..MediaItem::default()
        }
    }

    #[test]
    fn artists_differing_only_in_case_are_one_and_an_empty_album_artist_falls_back() {
        let tracks = [
            track(Some("Abba"), None),
            track(Some("ABBA"), None),
            track(Some(""), Some("Foo")),
        ];
        assert_eq!(filed_artist_names(&tracks), ["ABBA", "Foo"]);
        assert!(on_artist_page(&tracks[2], "foo"));
    }

    /// ADR-0132 — an album is an audiobook when any of its tracks is, as
    /// its detail decides, whichever track the listing meets first.
    #[test]
    fn an_album_is_an_audiobook_when_any_track_is() {
        let at = |path: &str| MediaItem {
            path: path.into(),
            probe: pharos_core::MediaProbe {
                album: Some("Widget Days".into()),
                ..pharos_core::MediaProbe::default()
            },
            ..track(Some("Ada Field"), None)
        };
        let tracks = [
            at("/elsewhere/Widget Days/1.mp3"),
            at("/libBooks/Widget Days/2.mp3"),
        ];
        let albums = aggregate_albums(&tracks, |_| true, |i| i.path.starts_with("/libBooks"));
        assert_eq!(albums.len(), 1);
        assert!(
            albums.first().is_some_and(|a| a.audiobook),
            "the second track is a book's"
        );
    }

    /// B1441 — an audiobook's page shows the description its chapters carry,
    /// as plain text; a music album shows none.
    #[test]
    fn an_audiobook_album_takes_its_chapters_description() {
        const BLURB: &str =
            "A clockmaker repairs one last clock and finds it keeps another town's time.";
        let at = |path: &str, overview: Option<&str>| MediaItem {
            path: path.into(),
            probe: pharos_core::MediaProbe {
                album: Some("Widget Days".into()),
                ..pharos_core::MediaProbe::default()
            },
            metadata: pharos_core::MediaMetadata {
                overview: overview.map(Into::into),
                ..pharos_core::MediaMetadata::default()
            },
            ..track(Some("Ada Field"), None)
        };
        let marked = format!("<p>{BLURB}</p>");
        let tracks = [
            at("/libBooks/Widget Days/1.m4b", Some(&marked)),
            at("/libBooks/Widget Days/2.m4b", Some(&marked)),
            at(
                "/libBooks/Widget Days/3.m4b",
                Some("Chapter three of a longer book, a stray tag."),
            ),
            at("/libBooks/Widget Days/4.m4b", None),
        ];
        let books = aggregate_albums(&tracks, |_| true, |i| i.path.starts_with("/libBooks"));
        assert_eq!(
            books.first().and_then(AlbumAgg::overview).as_deref(),
            Some(BLURB),
            "most chapters' text, without its markup"
        );
        let music = aggregate_albums(&tracks, |_| true, |_| false);
        assert_eq!(music.first().and_then(AlbumAgg::overview), None);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod synth_parent_tests {
    use super::{resolve_parent_filter, ParentResolution};
    use crate::api::jellyfin::dto::{season_id_for_key, series_id_for_key};
    use pharos_core::{MediaItem, MediaKind, MediaStore, ParentFilter, SeriesInfo};

    async fn state_with(shows: &[(u64, &str)]) -> crate::state::AppState {
        let stores = crate::state::Stores::connect("sqlite::memory:")
            .await
            .unwrap();
        let state = crate::state::AppState::new(stores, "t".into());
        for (id, show) in shows {
            put_episode(&state, *id, show).await;
        }
        state
    }

    async fn put_episode(state: &crate::state::AppState, id: u64, show: &str) {
        state
            .stores
            .put(MediaItem {
                id,
                path: format!("/tv/{show}/S01E01.mkv").into(),
                title: "Pilot".into(),
                kind: MediaKind::Episode,
                series: Some(SeriesInfo {
                    series_name: show.into(),
                    season_number: Some(1),
                    episode_number: Some(1),
                    series_folder: Some(format!("/tv/{show}")),
                    series_year: None,
                    series_key: None,
                }),
                ..Default::default()
            })
            .await
            .unwrap();
    }

    /// Lookups by outcome since the last call: a snapshot drains the counters.
    fn lookups(
        rec: &metrics_util::debugging::DebuggingRecorder,
    ) -> std::collections::HashMap<String, u64> {
        use metrics_util::debugging::DebugValue;
        pharos_test_metrics::snapshotter(rec)
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(ck, _, _, _)| ck.key().name() == "pharos_synth_parent_lookup_total")
            .filter_map(|(ck, _, _, v)| {
                let outcome = ck.key().labels().find(|l| l.key() == "outcome")?;
                match v {
                    DebugValue::Counter(n) => Some((outcome.value().to_string(), n)),
                    _ => None,
                }
            })
            .collect()
    }

    fn count(seen: &std::collections::HashMap<String, u64>, outcome: &str) -> u64 {
        seen.get(outcome).copied().unwrap_or(0)
    }

    #[tokio::test]
    async fn a_known_synth_parent_resolves_from_the_memo_without_a_rescan() {
        let rec = metrics_util::debugging::DebuggingRecorder::new();
        let _g = metrics::set_default_local_recorder(&rec);
        let state = state_with(&[(1, "Buffy")]).await;
        let series = series_id_for_key(Some("/tv/Buffy"), "Buffy");
        let season = season_id_for_key(Some("/tv/Buffy"), "Buffy", 1);

        for _ in 0..3 {
            let got = resolve_parent_filter(&state, Some(&series)).await.unwrap();
            assert!(matches!(
                got,
                ParentResolution::Filter(ParentFilter::Series { ref name, .. }) if name == "Buffy"
            ));
        }
        let got = resolve_parent_filter(&state, Some(&season)).await.unwrap();
        assert!(matches!(
            got,
            ParentResolution::Filter(ParentFilter::Season { season: 1, .. })
        ));
        let seen = lookups(&rec);
        assert_eq!(count(&seen, "rebuilt"), 1, "one scan builds the memo");
        assert_eq!(count(&seen, "hit"), 3);
    }

    #[tokio::test]
    async fn an_unknown_id_does_not_rescan_until_the_library_changes() {
        let rec = metrics_util::debugging::DebuggingRecorder::new();
        let _g = metrics::set_default_local_recorder(&rec);
        let state = state_with(&[(1, "Buffy")]).await;
        let alpha = series_id_for_key(Some("/tv/Alpha"), "Alpha");

        for _ in 0..2 {
            let got = resolve_parent_filter(&state, Some(&alpha)).await.unwrap();
            assert!(matches!(got, ParentResolution::Empty));
        }
        let seen = lookups(&rec);
        assert_eq!(count(&seen, "rebuilt"), 1);
        assert_eq!(count(&seen, "miss"), 1, "a current memo answers no");

        put_episode(&state, 2, "Alpha").await;
        state.notify_library_changed();
        let got = resolve_parent_filter(&state, Some(&alpha)).await.unwrap();
        assert!(matches!(
            got,
            ParentResolution::Filter(ParentFilter::Series { ref name, .. }) if name == "Alpha"
        ));
        assert_eq!(
            count(&lookups(&rec), "rebuilt"),
            1,
            "a newer library rebuilds"
        );
    }

    #[tokio::test]
    async fn a_known_id_answers_at_once_when_the_library_moves_and_refreshes_behind() {
        let rec = metrics_util::debugging::DebuggingRecorder::new();
        let _g = metrics::set_default_local_recorder(&rec);
        let state = state_with(&[(1, "Buffy")]).await;
        let buffy = series_id_for_key(Some("/tv/Buffy"), "Buffy");
        let alpha = series_id_for_key(Some("/tv/Alpha"), "Alpha");
        resolve_parent_filter(&state, Some(&buffy)).await.unwrap();
        lookups(&rec);

        put_episode(&state, 2, "Alpha").await;
        state.notify_library_changed();
        let got = resolve_parent_filter(&state, Some(&buffy)).await.unwrap();
        assert!(matches!(
            got,
            ParentResolution::Filter(ParentFilter::Series { .. })
        ));
        assert_eq!(count(&lookups(&rec), "stale"), 1, "no wait on the rebuild");

        // The background refresh lands, so the new show resolves without one.
        let mut landed = false;
        for _ in 0..500 {
            if state
                .synth_parents_memo()
                .is_some_and(|m| m.filters.contains_key(&alpha))
            {
                landed = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(landed, "the background refresh did not land within 5 s");
        let got = resolve_parent_filter(&state, Some(&alpha)).await.unwrap();
        assert!(matches!(
            got,
            ParentResolution::Filter(ParentFilter::Series { ref name, .. }) if name == "Alpha"
        ));
        assert_eq!(count(&lookups(&rec), "hit"), 1);
    }

    #[test]
    fn lookup_labels_are_distinct() {
        use super::SynthParentLookup::{Hit, Miss, Rebuilt, Stale};
        let labels: std::collections::HashSet<_> = [Hit, Stale, Miss, Rebuilt]
            .iter()
            .map(|o| o.label())
            .collect();
        assert_eq!(labels.len(), 4);
    }
}

#[cfg(test)]
mod sort_field_tests {
    use super::*;

    #[test]
    fn sort_by_is_case_insensitive_and_unknown_tokens_sort_by_sort_name() {
        assert_eq!(sort_primary(Some("dateCreated")), SortPrimary::DateCreated);
        assert_eq!(sort_primary(Some("RANDOM")), SortPrimary::Random);
        assert_eq!(sort_primary(Some("Bogus")), SortPrimary::SortName);
        assert_eq!(sort_primary(Some(",Name")), SortPrimary::Name);
        assert_eq!(
            SortField::parse_list("dateCreated,sortname"),
            vec![SortField::DateCreated, SortField::SortName]
        );
        assert_eq!(sort_primary(None), SortPrimary::SortName);
    }

    #[test]
    fn an_unknown_trailing_token_forces_the_chain_but_tie_breaks_do_not() {
        assert!(!sort_needs_chain(
            Some("ParentIndexNumber,IndexNumber,sortname"),
            &[]
        ));
        assert!(sort_needs_chain(Some("SortName,Bogus"), &[]));
    }

    #[test]
    fn chain_folds_an_unknown_token_into_sort_name() {
        assert_eq!(sort_chain("SortName,Bogus", &[], false).len(), 1);
    }
}

#[cfg(test)]
mod album_scope_tests {
    use super::AlbumScope;

    #[test]
    fn album_scope_labels_are_distinct_and_stable() {
        let labels: Vec<_> = AlbumScope::ALL.iter().map(|s| s.label()).collect();
        assert_eq!(labels, ["all", "library", "not_a_library"]);
    }

    #[test]
    fn a_scope_is_counted_under_its_label() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let recorder = DebuggingRecorder::new();
        let snap = pharos_test_metrics::snapshotter(&recorder);
        metrics::with_local_recorder(&recorder, || AlbumScope::Library.record());
        let counted: Vec<_> = snap
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(ck, ..)| ck.key().name() == "pharos_album_list_scope_total")
            .map(|(ck, .., v)| {
                let scope = ck
                    .key()
                    .labels()
                    .find(|l| l.key() == "scope")
                    .map(|l| l.value().to_owned());
                (scope, matches!(v, DebugValue::Counter(1)))
            })
            .collect();
        assert_eq!(counted, [(Some("library".to_owned()), true)]);
    }
}
