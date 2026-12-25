use crate::api::jellyfin::ci_query::CiQuery;
use crate::{
    api::jellyfin::{auth_extractor::AuthUser, dto::SystemInfoDto},
    state::AppState,
};
use actix_web::{error, web, HttpResponse, Responder};
use pharos_core::{PreferenceStore, TokenStore};
use pharos_store_sqlx::ServerConfigStore;
use serde::Deserialize;

pub fn register(cfg: &mut web::ServiceConfig) {
    // T31: lowercase-only routes; `LowercasePath` middleware folds the
    // PascalCase requests jellyfin-web sends onto these.
    cfg.route("/system/info", web::get().to(system_info))
        .route("/system/info/public", web::get().to(system_info_public))
        // Dashboard "Paths" storage panel — real per-folder free/used disk
        // figures (statvfs) in Jellyfin's fixed named-slot shape. An absent
        // slot spins forever, so `system_storage` always emits all seven.
        .route("/system/info/storage", web::get().to(system_storage))
        .route("/system/configuration", web::get().to(system_configuration))
        // Named config sub-sections the dashboard fetches (Networking →
        // `network`, Live TV → `livetv`, …). Without a GET these 404'd and the
        // section threw instead of rendering its (default) form.
        .route(
            "/system/configuration/{key}",
            web::get().to(system_configuration_named),
        )
        // 10.11 Backups dashboard page lists backups; pharos has no backup
        // feature, so an empty list renders the "no backups" state cleanly.
        .route("/backup", web::get().to(empty_backup_list))
        .route("/system/endpoint", web::get().to(system_endpoint))
        .route(
            "/displaypreferences/{id}",
            web::get().to(display_preferences),
        )
        .route(
            "/displaypreferences/{id}",
            web::post().to(display_preferences_update),
        )
        .route(
            "/users/{user_id}/configuration",
            web::post().to(user_configuration_update),
        )
        .route("/playback/bitratetest", web::get().to(bitrate_test))
        // Localization endpoints — clients pull these once at
        // startup to populate language / country dropdowns. Empty
        // arrays keep the dropdown rendering ("no choices") without
        // 404 cascade. Real localization data lands when pharos has
        // a settings UI.
        .route(
            "/localization/cultures",
            web::get().to(localization_cultures),
        )
        .route(
            "/localization/countries",
            web::get().to(localization_countries),
        )
        .route(
            "/localization/parentalratings",
            web::get().to(localization_parental_ratings),
        )
        .route("/localization/options", web::get().to(localization_options))
        // Per-client device listing — admin dashboard reads this.
        .route("/devices", web::get().to(devices_list))
        .route("/devices", web::delete().to(delete_device))
        .route("/devices/info", web::get().to(devices_list))
        .route("/devices/options", web::post().to(device_options))
        // MediaSegments (Skip Intro / Skip Outro): serves the item's
        // detected + chapter-derived segments in Jellyfin wire shape (T86).
        .route("/mediasegments/{item_id}", web::get().to(media_segments));
}

#[derive(serde::Deserialize)]
struct BitrateTestQuery {
    #[serde(default = "default_bitrate_size")]
    size: usize,
}

fn default_bitrate_size() -> usize {
    500_000
}

/// Fill `n` bytes with high-entropy noise.
///
/// B161 — the payload of a THROUGHPUT test must not compress. A xorshift64*
/// stream is incompressible in practice and costs a few ns per 8 bytes, so
/// there is no reason to send anything cheaper. Seeded by a constant: the
/// bytes are meaningless, only their incompressibility matters, and a fixed
/// seed keeps the handler deterministic for tests.
fn incompressible(n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(n);
    let mut x: u64 = 0x2545_F491_4F6C_DD1D;
    while out.len() < n {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let take = (n - out.len()).min(8);
        out.extend_from_slice(&x.to_le_bytes()[..take]);
    }
    out
}

async fn bitrate_test(q: CiQuery<BitrateTestQuery>) -> impl Responder {
    // Real Jellyfin streams `Size` bytes for the client to measure throughput,
    // and jellyfin-web divides the byte COUNT it asked for by the wall time to
    // get a bandwidth figure it then picks a bitrate from.
    //
    // B161 — this used to send `vec![0u8; n]`. Zeros are perfectly
    // compressible: the instant anything on the path gzips (which is exactly
    // what B162 turns on for the static bundle), 3 MB of zeros goes out as a
    // few KB, the client concludes the link is roughly a thousand times faster
    // than it is, and picks a bitrate that cannot be sustained — arriving at
    // B81's rebuffering from the opposite direction. Two independent guards, so
    // neither one silently becoming untrue re-opens it:
    //   1. the body is incompressible noise, so compressing it gains nothing;
    //   2. `Content-Encoding: identity` tells every compressing layer (actix
    //      middleware, angie, any future CDN) to leave it alone.
    let n = q.size.min(50 * 1024 * 1024); // cap at 50 MB so abuse can't DoS
    HttpResponse::Ok()
        .content_type("application/octet-stream")
        .insert_header((actix_web::http::header::CONTENT_ENCODING, "identity"))
        .body(incompressible(n))
}

async fn system_configuration() -> impl Responder {
    // Faithful-partial `ServerConfiguration` (V38): the exact subset pharos
    // reports. jellyfin-web tolerates the omitted fields; typed here so the
    // shape is compile-visible. `UICulture` keeps its SDK acronym casing via
    // an explicit rename (PascalCase would emit "UiCulture").
    crate::api::jellyfin::wire::json(&ServerConfigurationDto {
        enable_metrics: true,
        enable_normalized_item_by_name_ids: true,
        enable_case_sensitive_item_ids: true,
        enable_external_content_in_suggestions: false,
        disable_live_tv_channel_user_data_name: true,
        server_name: "pharos",
        ui_culture: "en-US",
        preferred_metadata_language: "en",
        metadata_country_code: "US",
        quick_connect_available: true,
        startup_wizard_completed: true,
    })
}

#[derive(serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct ServerConfigurationDto {
    enable_metrics: bool,
    enable_normalized_item_by_name_ids: bool,
    enable_case_sensitive_item_ids: bool,
    enable_external_content_in_suggestions: bool,
    disable_live_tv_channel_user_data_name: bool,
    server_name: &'static str,
    #[serde(rename = "UICulture")]
    ui_culture: &'static str,
    preferred_metadata_language: &'static str,
    metadata_country_code: &'static str,
    quick_connect_available: bool,
    startup_wizard_completed: bool,
}

/// Default objects for the dashboard's named config sub-sections. pharos
/// doesn't persist these (its config is the toml file), but returning a
/// well-shaped default lets each dashboard page render its form fields with
/// sensible values instead of throwing on a 404 / undefined access.
///
/// The stored overlay holds what an admin saved, which for `livetv` includes
/// tuner and guide provider URLs and their credentials, so it is shown to
/// admins only; any other signed-in user gets the defaults, counted under
/// `pharos_named_config_withheld_total`.
async fn system_configuration_named(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> Result<impl Responder, actix_web::Error> {
    let key = path.into_inner().to_ascii_lowercase();
    // Faithful-partial config sub-sections (V38): typed defaults serialized to
    // a Value so the persisted-overlay merge below still applies. Acronym
    // fields (UPnP / IPv4 / IPv6 / RemoteIPFilter) carry explicit renames.
    let mut body = match key.as_str() {
        "network" => serde_json::to_value(NetworkConfigurationDto {
            base_url: "",
            enable_https: false,
            require_https: false,
            internal_http_port: 8096,
            internal_https_port: 8920,
            public_http_port: 8096,
            public_https_port: 8920,
            auto_discovery: false,
            enable_upnp: false,
            enable_remote_access: true,
            enable_ipv4: true,
            enable_ipv6: false,
            ignore_virtual_interfaces: true,
            enable_published_server_uri_by_request: false,
            local_network_subnets: Vec::new(),
            local_network_addresses: Vec::new(),
            known_proxies: Vec::new(),
            remote_ip_filter: Vec::new(),
            is_remote_ip_filter_blacklist: false,
            published_server_uri_by_subnet: Vec::new(),
            virtual_interface_names: vec!["veth"],
        })
        .unwrap_or_default(),
        "livetv" => serde_json::to_value(LiveTvOptionsDto {
            guide_days: None,
            enable_movie_providers: true,
            recording_path: "",
            movie_recording_path: "",
            series_recording_path: "",
            enable_recording_subfolders: false,
            enable_original_audio_with_encoded_recordings: false,
            tuner_hosts: Vec::new(),
            listing_providers: Vec::new(),
        })
        .unwrap_or_default(),
        "encoding" => serde_json::to_value(EncodingOptionsDto {
            encoding_thread_count: -1,
            hardware_acceleration_type: "none",
            enable_throttling: false,
            transcoding_temp_path: "",
            allow_hevc_encoding: true,
        })
        .unwrap_or_default(),
        // Unknown key → an empty object (still valid JSON the form can read).
        _ => serde_json::Value::Object(serde_json::Map::new()),
    };
    if !user.0.policy.admin {
        metrics::counter!("pharos_named_config_withheld_total").increment(1);
        tracing::debug!(user = %user.0.name, key, "named configuration shown without its stored values");
        return Ok(crate::api::jellyfin::wire::json(&body));
    }
    // T72 — overlay any persisted section blob on the shaped defaults so a
    // dashboard change (POST to the same key) is reflected here and survives
    // restart. Stored keys win; keys pharos didn't persist keep their default.
    if let Some(raw) = state
        .stores
        .load_named_config(&key)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?
    {
        if let (Some(base), Ok(serde_json::Value::Object(stored))) = (
            body.as_object_mut(),
            serde_json::from_str::<serde_json::Value>(&raw),
        ) {
            for (k, v) in stored {
                base.insert(k, v);
            }
        }
    }
    Ok(crate::api::jellyfin::wire::json(&body))
}

/// Faithful-partial `NetworkConfiguration` default (V38).
#[derive(serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct NetworkConfigurationDto {
    base_url: &'static str,
    enable_https: bool,
    require_https: bool,
    internal_http_port: u16,
    internal_https_port: u16,
    public_http_port: u16,
    public_https_port: u16,
    auto_discovery: bool,
    #[serde(rename = "EnableUPnP")]
    enable_upnp: bool,
    enable_remote_access: bool,
    #[serde(rename = "EnableIPv4")]
    enable_ipv4: bool,
    #[serde(rename = "EnableIPv6")]
    enable_ipv6: bool,
    ignore_virtual_interfaces: bool,
    enable_published_server_uri_by_request: bool,
    local_network_subnets: Vec<&'static str>,
    local_network_addresses: Vec<&'static str>,
    known_proxies: Vec<&'static str>,
    #[serde(rename = "RemoteIPFilter")]
    remote_ip_filter: Vec<&'static str>,
    #[serde(rename = "IsRemoteIPFilterBlacklist")]
    is_remote_ip_filter_blacklist: bool,
    published_server_uri_by_subnet: Vec<&'static str>,
    virtual_interface_names: Vec<&'static str>,
}

/// Faithful-partial `LiveTvOptions` default (V38). `GuideDays` is nullable.
#[derive(serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct LiveTvOptionsDto {
    guide_days: Option<u32>,
    enable_movie_providers: bool,
    recording_path: &'static str,
    movie_recording_path: &'static str,
    series_recording_path: &'static str,
    enable_recording_subfolders: bool,
    enable_original_audio_with_encoded_recordings: bool,
    tuner_hosts: Vec<&'static str>,
    listing_providers: Vec<&'static str>,
}

/// Faithful-partial `EncodingOptions` default (V38). `EncodingThreadCount` is
/// a signed `-1` ("auto") in the SDK.
#[derive(serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct EncodingOptionsDto {
    encoding_thread_count: i32,
    hardware_acceleration_type: &'static str,
    enable_throttling: bool,
    transcoding_temp_path: &'static str,
    allow_hevc_encoding: bool,
}

async fn empty_backup_list() -> impl Responder {
    // `GET /Backups` — an empty `List<BackupInfo>`. Typed empty vec (V38).
    crate::api::jellyfin::wire::json(&Vec::<serde_json::Value>::new())
}

async fn system_storage(state: web::Data<AppState>) -> impl Responder {
    // `SystemStorageInfo` (`GET /System/Info/Storage`) — the dashboard "Paths"
    // panel reads seven fixed folder slots by name (`CacheFolder`,
    // `ImageCacheFolder`, …). For each it draws a `UsedSpace / (UsedSpace +
    // FreeSpace)` bar — a MISSING slot renders an indeterminate spinner (the
    // old empty-`Folders` stub left every card spinning at "? / ?"). We fill
    // each slot with the configured directory (else its advertised default)
    // and real `statvfs` figures for the disk backing it.
    let f = &state.storage_folders;
    let body = SystemStorageInfoDto {
        cache_folder: folder_storage(f.cache.as_deref(), "/var/lib/pharos/cache"),
        image_cache_folder: folder_storage(f.image_cache.as_deref(), "/var/lib/pharos/cache"),
        program_data_folder: folder_storage(f.program_data.as_deref(), "/var/lib/pharos"),
        log_folder: folder_storage(f.log.as_deref(), "/var/log/pharos"),
        internal_metadata_folder: folder_storage(f.metadata.as_deref(), "/var/lib/pharos/metadata"),
        transcoding_temp_folder: folder_storage(
            f.transcodes.as_deref(),
            "/var/lib/pharos/transcodes",
        ),
        web_folder: folder_storage(f.web.as_deref(), "/usr/share/jellyfin-web"),
    };
    crate::api::jellyfin::wire::json(&body)
}

/// `SystemStorageInfo` — the seven fixed, named folder slots jellyfin-web's
/// storage panel renders. A slot left `None` is drawn as a spinner, so we
/// always emit every slot (V38 typed DTO).
#[derive(serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct SystemStorageInfoDto {
    cache_folder: Option<FolderStorageDto>,
    image_cache_folder: Option<FolderStorageDto>,
    program_data_folder: Option<FolderStorageDto>,
    log_folder: Option<FolderStorageDto>,
    internal_metadata_folder: Option<FolderStorageDto>,
    transcoding_temp_folder: Option<FolderStorageDto>,
    web_folder: Option<FolderStorageDto>,
}

/// One folder's disk figures. jellyfin-web reads `Path` (label) plus
/// `UsedSpace` and `FreeSpace`, drawing the bar as `Used / (Used + Free)`.
/// It does NOT read a `TotalSpace` field — it derives total itself. Bytes,
/// base-1024.
#[derive(serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct FolderStorageDto {
    path: String,
    free_space: u64,
    used_space: u64,
}

/// Build a folder slot: report `configured` if set, else the advertised
/// `fallback` path, with `statvfs` figures for the disk backing it. The
/// `Path` string is always the intended dir (even if not yet created —
/// like real Jellyfin); the figures come from the nearest existing
/// ancestor so a not-yet-created cache dir still shows its volume's space.
fn folder_storage(
    configured: Option<&std::path::Path>,
    fallback: &str,
) -> Option<FolderStorageDto> {
    let path = configured
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| std::path::PathBuf::from(fallback));
    let (free_space, used_space) = disk_free_used(&path)?;
    Some(FolderStorageDto {
        path: path.to_string_lossy().into_owned(),
        free_space,
        used_space,
    })
}

/// `(free, used)` bytes for the filesystem backing `path`, walking up to the
/// nearest existing ancestor (a configured-but-not-yet-created dir still
/// resolves to its parent volume). `None` only if no ancestor exists or the
/// syscall fails — the caller then omits the slot (spinner), which is the
/// honest signal that we truly couldn't read the disk.
#[cfg(unix)]
fn disk_free_used(path: &std::path::Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let mut probe = path;
    let existing = loop {
        if probe.exists() {
            break probe;
        }
        probe = probe.parent()?;
    };
    let c_path = std::ffi::CString::new(existing.as_os_str().as_bytes()).ok()?;
    // SAFETY: `c_path` is a valid NUL-terminated path; `st` is fully
    // initialised by `statvfs` on success (return 0).
    let (blocks, bavail, frsize) = unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c_path.as_ptr(), &mut st) != 0 {
            return None;
        }
        (st.f_blocks as u64, st.f_bavail as u64, st.f_frsize as u64)
    };
    let total = blocks.saturating_mul(frsize);
    let free = bavail.saturating_mul(frsize);
    Some((free, total.saturating_sub(free)))
}

#[cfg(not(unix))]
fn disk_free_used(_path: &std::path::Path) -> Option<(u64, u64)> {
    None
}

async fn system_endpoint(req: actix_web::HttpRequest) -> impl Responder {
    // `EndpointInfo` — both fields no-default in the SDK; typed per B78/V38.
    crate::api::jellyfin::wire::json(&endpoint_info(&req))
}

/// What the client should believe about where it is. jellyfin-web reads
/// `IsInNetwork` to choose between the user's HOME and INTERNET streaming
/// quality settings, and Jellyfin answers it from the request's address. This
/// used to be hard-coded `true`, so a WAN viewer was handed the home profile —
/// its "Auto" bitrate probe then measured a fast burst, chose ≥25 Mbps, and
/// jellyfin-web's hls.js dropped to a 6 s buffer on that setting, which is one
/// segment of headroom on a link that had just shown it needed more (B211).
/// Same address rule PlaybackInfo already applies for the remote bitrate cap
/// (B81), so the two surfaces agree on who is remote.
fn endpoint_info(req: &actix_web::HttpRequest) -> EndpointInfoDto {
    let ip = req
        .connection_info()
        .realip_remote_addr()
        .and_then(super::items::parse_client_ip);
    EndpointInfoDto {
        is_local: ip.is_some_and(|ip| ip.is_loopback()),
        is_in_network: !super::items::client_is_remote(req),
    }
}

/// Jellyfin `EndpointInfo` (`GET /System/Endpoint`).
#[derive(serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct EndpointInfoDto {
    is_local: bool,
    is_in_network: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
struct DisplayPrefsQuery {
    #[serde(default = "default_client")]
    client: String,
    #[serde(default)]
    #[allow(dead_code)]
    user_id: Option<String>,
}

fn default_client() -> String {
    "emby".into()
}

async fn display_preferences(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
    q: CiQuery<DisplayPrefsQuery>,
) -> Result<impl Responder, actix_web::Error> {
    let dp_id = path.into_inner();
    let stored = state
        .stores
        .get_display_preferences(user.0.id, &dp_id, &q.client)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let body = match stored {
        Some(json) => {
            serde_json::from_str(&json).unwrap_or_else(|_| default_prefs(&dp_id, &q.client))
        }
        None => default_prefs(&dp_id, &q.client),
    };
    Ok(crate::api::jellyfin::wire::json(&body))
}

/// Jellyfin `DisplayPreferencesDto` — native clients read this at startup.
/// Typed per B78/V38 (the stored-override path stays arbitrary JSON, so
/// `default_prefs` serializes the typed default to a `Value`).
#[derive(serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct DisplayPreferencesDto {
    id: String,
    view_type: &'static str,
    sort_by: &'static str,
    remember_indexing: bool,
    primary_image_height: u32,
    primary_image_width: u32,
    custom_prefs: std::collections::HashMap<String, String>,
    scroll_direction: &'static str,
    show_backdrop: bool,
    remember_sorting: bool,
    sort_order: &'static str,
    show_sidebar: bool,
    client: String,
}

fn default_prefs(id: &str, client: &str) -> serde_json::Value {
    serde_json::to_value(DisplayPreferencesDto {
        id: id.to_string(),
        view_type: "",
        sort_by: "SortName",
        remember_indexing: false,
        primary_image_height: 0,
        primary_image_width: 0,
        custom_prefs: std::collections::HashMap::new(),
        scroll_direction: "Vertical",
        show_backdrop: true,
        remember_sorting: false,
        sort_order: "Ascending",
        show_sidebar: false,
        client: client.to_string(),
    })
    .unwrap_or_else(|_| serde_json::json!({}))
}

async fn display_preferences_update(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
    q: CiQuery<DisplayPrefsQuery>,
    body: web::Json<serde_json::Value>,
) -> Result<impl Responder, actix_web::Error> {
    let dp_id = path.into_inner();
    let json = serde_json::to_string(&body.into_inner())
        .map_err(|e| error::ErrorBadRequest(e.to_string()))?;
    state
        .stores
        .set_display_preferences(user.0.id, &dp_id, &q.client, &json)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    Ok(HttpResponse::NoContent().finish())
}

/// Reconstruct the URL clients should advertise when telling other
/// clients to connect here.
///
/// Derived from the request's Host header + scheme — the canonical
/// Jellyfin "use whatever URL the client just hit you on" pattern.
/// Used by casting / SyncPlay clients to publish a reachable URL to
/// peer sessions.
fn derive_local_address(req: &actix_web::HttpRequest) -> String {
    let conn = req.connection_info();
    let scheme = conn.scheme();
    let host = conn.host();
    format!("{scheme}://{host}")
}

async fn user_configuration_update(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
    body: web::Json<serde_json::Value>,
) -> Result<impl Responder, actix_web::Error> {
    // V9 spirit: a bearer may write its OWN configuration. An ADMIN may write
    // anyone's — jellyfin-web's "Edit user -> Playback" page posts here for the
    // account being edited, so self-only made that page silently 403 and left
    // an operator unable to set up an account for someone else. Jellyfin gates
    // the same endpoint on elevation rather than identity. Nothing here carries
    // policy or credentials, so this widens preference-setting only.
    write_user_configuration(&state, &user, path.into_inner(), body.into_inner()).await
}

/// `POST /Users/Configuration` (Jellyfin 10.11/12 SDK
/// `updateUserConfiguration`): the user is the bearer unless an admin names
/// another with `userId`.
pub(super) async fn set_own_configuration(
    state: web::Data<AppState>,
    user: AuthUser,
    q: crate::api::jellyfin::ci_query::CiQuery<crate::api::jellyfin::admin::TargetUserQuery>,
    body: web::Json<serde_json::Value>,
) -> Result<impl Responder, actix_web::Error> {
    let target = q
        .user_id
        .clone()
        .unwrap_or_else(|| user.0.id.0.simple().to_string());
    write_user_configuration(&state, &user, target, body.into_inner()).await
}

async fn write_user_configuration(
    state: &AppState,
    user: &AuthUser,
    target_str: String,
    mut body: serde_json::Value,
) -> Result<HttpResponse, actix_web::Error> {
    let bearer = user.0.id.0.simple().to_string();
    let target = if target_str == bearer {
        user.0.id
    } else {
        crate::api::jellyfin::admin::require_admin(user)?;
        let parsed = uuid::Uuid::parse_str(&target_str)
            .map_err(|_| error::ErrorBadRequest("invalid user id"))?;
        pharos_core::UserId(parsed)
    };
    keep_stored_description_language(state, target, &mut body).await?;
    let json = serde_json::to_string(&body).map_err(|e| error::ErrorBadRequest(e.to_string()))?;
    state
        .stores
        .set_user_configuration(target, &json)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    Ok(HttpResponse::NoContent().finish())
}

/// `DescriptionLanguagePreference` is a pharos key (V474) that stock Jellyfin
/// clients do not know. A client that round-trips the configuration through
/// a typed model drops it, and the save replaces the whole document, so the
/// user's description language would silently reset to English. Carry the
/// stored value over when the body omits the key; an explicit value (even
/// `""`) still wins.
async fn keep_stored_description_language(
    state: &AppState,
    target: pharos_core::UserId,
    body: &mut serde_json::Value,
) -> Result<(), actix_web::Error> {
    const KEY: &str = "DescriptionLanguagePreference";
    let Some(obj) = body.as_object_mut() else {
        return Ok(());
    };
    if obj.contains_key(KEY) {
        return Ok(());
    }
    let stored = state
        .stores
        .get_user_configuration(target)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    if let Some(value) = stored
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|cfg| cfg.get(KEY).cloned())
    {
        obj.insert(KEY.into(), value);
    }
    Ok(())
}

/// We advertise a Jellyfin schema version >= jellyfin-web's
/// `minServerVersion` so unmodified clients accept us. The pharos
/// internal version (`state.version`) is unaffected — see `/info` for
/// the real one. Bump this when targeting a newer jellyfin-web build.
const ADVERTISED_JELLYFIN_VERSION: &str = "10.11.0";

/// `/System/Info/Public` — UNAUTHENTICATED. Serve only Jellyfin's
/// `PublicSystemInfo` subset, exactly like the real server. This previously
/// aliased the full (authenticated) `/System/Info` handler, exposing the
/// whole SystemInfo shape — the path values were hardcoded placeholders, not
/// real paths, but an anonymous caller has no business seeing server
/// internals at all (V9 hygiene).
async fn system_info_public(
    state: web::Data<AppState>,
    req: actix_web::HttpRequest,
) -> impl Responder {
    let branding = state.effective_branding().await;
    let server_name = branding
        .server_name
        .unwrap_or_else(|| state.server_name.clone());
    // Typed DTO + SIMD (sonic-rs) serialization — replaces the hand-built
    // json! so every wire field is compile-visible and auditable (the
    // json!→DTO sweep; kotlin-strictness class B13/B63/B64).
    crate::api::jellyfin::wire::json(&pharos_jellyfin_api::dto::PublicSystemInfoDto {
        id: state.server_id.clone(),
        server_name,
        version: ADVERTISED_JELLYFIN_VERSION.to_string(),
        product_name: "Jellyfin Server",
        operating_system: std::env::consts::OS,
        local_address: derive_local_address(&req),
        startup_wizard_completed: true,
    })
}

async fn system_info(
    state: web::Data<AppState>,
    req: actix_web::HttpRequest,
    _user: crate::api::jellyfin::auth_extractor::AuthUser,
) -> impl Responder {
    let _ = state.version;
    let branding = state.effective_branding().await;
    let server_name = branding
        .server_name
        .unwrap_or_else(|| state.server_name.clone());
    crate::api::jellyfin::wire::json(&SystemInfoDto {
        id: state.server_id.clone(),
        server_name,
        version: ADVERTISED_JELLYFIN_VERSION.to_string(),
        product_name: "Jellyfin Server",
        operating_system: std::env::consts::OS,
        local_address: derive_local_address(&req),
        startup_wizard_completed: true,
        cast_receiver_id: pharos_jellyfin_api::dto::CAST_RECEIVER_STABLE_ID,
        cast_receiver_applications: pharos_jellyfin_api::dto::CAST_RECEIVER_APPLICATIONS.into(),
        operating_system_display_name: "pharos",
        has_pending_restart: false,
        is_shutting_down: false,
        supports_library_monitor: false,
        web_socket_port_number: 8096,
        completed_installations: vec![],
        can_self_restart: false,
        can_launch_web_browser: false,
        program_data_path: "/var/lib/pharos",
        web_path: "/usr/share/jellyfin-web",
        items_by_name_path: "/var/lib/pharos/itemsbyname",
        cache_path: "/var/lib/pharos/cache",
        log_path: "/var/log/pharos",
        internal_metadata_path: "/var/lib/pharos/metadata",
        transcoding_temp_path: "/var/lib/pharos/transcodes",
        has_update_available: false,
        encoder_location: "System",
        system_architecture: std::env::consts::ARCH,
    })
}

/// A curated list of the languages pharos clients are most likely to
/// pick for audio + subtitle preferences. Pharos doesn't ship the
/// full ICU locale catalogue — that would bloat the binary for a
/// dropdown — but the slice covers ~95% of clients in practice. If a
/// user needs an exotic locale they can type it into the prefs view's
/// text field (which is the canonical source of truth).
async fn localization_cultures(_user: AuthUser) -> impl Responder {
    crate::api::jellyfin::wire::json(&LOCALIZATION_CULTURES)
}

pub(crate) const LOCALIZATION_CULTURES: &[Culture] = &[
    Culture::new("English", "en", "eng"),
    Culture::new("Spanish", "es", "spa"),
    Culture::new("French", "fr", "fre"),
    Culture::new("German", "de", "ger"),
    Culture::new("Italian", "it", "ita"),
    Culture::new("Portuguese", "pt", "por"),
    Culture::new("Dutch", "nl", "dut"),
    Culture::new("Russian", "ru", "rus"),
    Culture::new("Polish", "pl", "pol"),
    Culture::new("Turkish", "tr", "tur"),
    Culture::new("Czech", "cs", "cze"),
    Culture::new("Swedish", "sv", "swe"),
    Culture::new("Norwegian", "no", "nor"),
    Culture::new("Danish", "da", "dan"),
    Culture::new("Finnish", "fi", "fin"),
    Culture::new("Greek", "el", "gre"),
    Culture::new("Hungarian", "hu", "hun"),
    Culture::new("Romanian", "ro", "rum"),
    Culture::new("Arabic", "ar", "ara"),
    Culture::new("Hebrew", "he", "heb"),
    Culture::new("Hindi", "hi", "hin"),
    Culture::new("Japanese", "ja", "jpn"),
    Culture::new("Korean", "ko", "kor"),
    Culture::new("Chinese", "zh", "chi"),
    Culture::new("Vietnamese", "vi", "vie"),
    Culture::new("Thai", "th", "tha"),
    Culture::new("Ukrainian", "uk", "ukr"),
    Culture::new("Indonesian", "id", "ind"),
];

#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct Culture {
    name: &'static str,
    display_name: &'static str,
    // Jellyfin uses an all-caps `ISO` in these keys
    // (`TwoLetterISOLanguageName`), not the `Iso` that PascalCase would
    // produce from the snake_case field. Real clients key off the exact
    // casing, so rename explicitly.
    #[serde(rename = "TwoLetterISOLanguageName")]
    two_letter_iso_language_name: &'static str,
    #[serde(rename = "ThreeLetterISOLanguageName")]
    three_letter_iso_language_name: &'static str,
    #[serde(rename = "ThreeLetterISOLanguageNames")]
    three_letter_iso_language_names: &'static [&'static str],
}

impl Culture {
    const fn new(name: &'static str, two: &'static str, three: &'static str) -> Self {
        Self {
            name,
            display_name: name,
            two_letter_iso_language_name: two,
            three_letter_iso_language_name: three,
            three_letter_iso_language_names: &[],
        }
    }
}

async fn localization_countries(_user: AuthUser) -> impl Responder {
    crate::api::jellyfin::wire::json(&COUNTRIES)
}

/// Jellyfin `CountryInfo`. The `ISO` acronym fields keep SDK casing via
/// explicit renames (PascalCase would emit "TwoLetterIsoRegionName").
#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct CountryInfoDto {
    name: &'static str,
    display_name: &'static str,
    #[serde(rename = "TwoLetterISORegionName")]
    two_letter_iso_region_name: &'static str,
    #[serde(rename = "ThreeLetterISORegionName")]
    three_letter_iso_region_name: &'static str,
}

const COUNTRIES: &[CountryInfoDto] = &[CountryInfoDto {
    name: "US",
    display_name: "United States",
    two_letter_iso_region_name: "US",
    three_letter_iso_region_name: "USA",
}];

/// `GET /Localization/ParentalRatings` — the rating catalogue jellyfin-web's
/// user-policy editor loads for its "maximum allowed rating" picker. Each
/// `{ Name, Value }` pairs a rating label with Jellyfin's numeric score
/// (higher = more restrictive); the score is what a future `MaxParentalRating`
/// comparison uses. Curated to the common US (MPAA/TV) + UK (BBFC) labels —
/// pharos doesn't ship the full localization DB, but this covers the ratings
/// real libraries carry. Reference data only: serving it does not by itself
/// enforce any rating limit (T68 enforcement is separate).
async fn localization_parental_ratings(_user: AuthUser) -> impl Responder {
    crate::api::jellyfin::wire::json(&PARENTAL_RATINGS)
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct ParentalRating {
    name: &'static str,
    value: u32,
}

impl ParentalRating {
    const fn new(name: &'static str, value: u32) -> Self {
        Self { name, value }
    }
}

/// Ordered least→most restrictive. Values follow Jellyfin's scoring
/// convention (approve/family low, adult high) so a `MaxParentalRating`
/// comparison is a simple `<=`.
const PARENTAL_RATINGS: &[ParentalRating] = &[
    ParentalRating::new("Approved", 1),
    ParentalRating::new("G", 1),
    ParentalRating::new("TV-Y", 1),
    ParentalRating::new("TV-G", 1),
    ParentalRating::new("PG", 5),
    ParentalRating::new("TV-PG", 5),
    ParentalRating::new("PG-13", 7),
    ParentalRating::new("TV-14", 7),
    ParentalRating::new("R", 9),
    ParentalRating::new("TV-MA", 9),
    ParentalRating::new("NC-17", 10),
    ParentalRating::new("X", 10),
];

async fn localization_options(_user: AuthUser) -> impl Responder {
    crate::api::jellyfin::wire::json(&LOCALIZATION_OPTIONS)
}

/// Jellyfin `LocalizationOption` (`{ Name, Value }`). Typed (V38).
#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct LocalizationOptionDto {
    name: &'static str,
    value: &'static str,
}

const LOCALIZATION_OPTIONS: &[LocalizationOptionDto] = &[LocalizationOptionDto {
    name: "English (US)",
    value: "en-US",
}];

/// `GET /Devices` + `/Devices/Info` — the device list. An admin sees every
/// device; anyone else sees only the devices they are signed in on, so they
/// can manage those devices' options themselves (ADR-0095).
/// Aggregated from the token store: each issued token is one device
/// record. Currently exposes (device_id, user_id, last_user_name).
async fn devices_list(
    state: web::Data<AppState>,
    user: AuthUser,
) -> Result<impl Responder, actix_web::Error> {
    use pharos_core::{TokenStore, UserStore};
    // We don't have a `list_all_tokens` API. Walk users, list tokens
    // per user. Phase 1 small-N — admins live with the per-user scan.
    let users = if user.0.policy.admin {
        state
            .stores
            .list()
            .await
            .map_err(|e| error::ErrorInternalServerError(e.to_string()))?
            .into_iter()
            .map(|u| (u.id, u.name))
            .collect::<Vec<_>>()
    } else {
        vec![(user.0.id, user.0.name.clone())]
    };
    let mut items: Vec<DeviceInfoLite> = Vec::new();
    for (uid, uname) in users {
        let tokens = state
            .stores
            .tokens_for(uid)
            .await
            .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
        for t in tokens {
            // A media or manage token is part of a session already listed.
            if crate::api::pharos::rpc::is_child_token_device(&t.device_id) {
                continue;
            }
            // Operator-set custom name (POST /Devices/Options), else the id.
            let display_name = state
                .stores
                .load_named_config(&format!("devname:{}", t.device_id))
                .await
                .ok()
                .flatten()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| t.device_id.clone());
            // Fallible: an empty list shown here would let the next save,
            // which sends the whole list, wipe the stored one.
            let no_direct_play_audio_codecs =
                crate::services::playback::try_denied_audio_codecs(&state, &t.device_id)
                    .await
                    .map_err(|e| {
                        tracing::warn!(device.id = %t.device_id, error = %e, "device list refused: sound formats unreadable");
                        error::ErrorInternalServerError(e)
                    })?;
            items.push(DeviceInfoLite {
                no_direct_play_audio_codecs,
                id: t.device_id,
                name: display_name,
                app_name: "Jellyfin",
                app_version: "0",
                last_user_id: uid.0.simple().to_string(),
                last_user_name: uname.clone(),
                date_last_activity: "1970-01-01T00:00:00.0000000Z",
            });
        }
    }
    let total = items.len() as u32;
    Ok(crate::api::jellyfin::wire::query_result(items, total, 0))
}

/// Faithful-partial `DeviceInfo` element for the admin device list (V38). The
/// SDK's `Capabilities` object is omitted — jellyfin-web tolerates its absence.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct DeviceInfoLite {
    id: String,
    name: String,
    app_name: &'static str,
    app_version: &'static str,
    last_user_id: String,
    last_user_name: String,
    date_last_activity: &'static str,
    /// Pharos extension (T130): audio codecs this device is never sent as a
    /// direct play. Absent when none are set, so the element stays Jellyfin's.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    no_direct_play_audio_codecs: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case", default)]
struct DeviceIdQuery {
    id: Option<String>,
}

/// `DELETE /Devices?id={deviceId}` — the dashboard "delete device" button.
/// Revokes every token issued to that device id (across all users), kicking
/// the device: its next request 401s and it must re-authenticate.
async fn delete_device(
    req: actix_web::HttpRequest,
    state: web::Data<AppState>,
    user: AuthUser,
    q: CiQuery<DeviceIdQuery>,
) -> Result<impl Responder, actix_web::Error> {
    use pharos_core::UserStore;
    if !user.0.policy.admin {
        return Err(error::ErrorForbidden("admin required"));
    }
    // 12.0 makes `id` an array; `CiQuery` joins repeated `id=` into one CSV.
    let device_ids: Vec<&str> =
        q.id.as_deref()
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
    if device_ids.is_empty() {
        return Err(error::ErrorBadRequest("missing id"));
    }
    // A child token's label (a session's media or manage token) is not a
    // device: deletion takes sessions only, so it would match nothing and
    // still answer success. Refused instead (CR on batch #1618).
    if let Some(label) = device_ids
        .iter()
        .find(|id| crate::api::pharos::rpc::is_child_token_device(&id.to_ascii_lowercase()))
    {
        tracing::warn!(device.id = %label, reason = "child_token_label", "device delete refused");
        return Err(error::ErrorBadRequest(
            "id names a token label, not a device",
        ));
    }
    let users = state
        .stores
        .list()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    // The admin's own device, deleted from its own dashboard, is the
    // admin signing themself out, not an admin revoke of someone.
    let own_device = match crate::api::jellyfin::auth_extractor::extract_token(&req) {
        Some(token) => state.stores.device_for_token(&token).await.ok().flatten(),
        None => None,
    };
    let mut revoked = 0u64;
    let mut affected = Vec::new();
    for device_id in &device_ids {
        for u in &users {
            let gone = state
                .stores
                .revoke_tokens_by_device(u.id, device_id)
                .await
                .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
            let dropped = gone.rows;
            // Only the live sessions the delete removed, with the app they
            // recorded; an API key is not a signed-in device (V1597).
            let by = if u.id == user.0.id && own_device.as_deref() == Some(*device_id) {
                crate::services::auth::RevokedBy::User
            } else {
                crate::services::auth::RevokedBy::Admin
            };
            if !gone.sessions.is_empty() {
                crate::services::auth::record_sessions_revoked(&u.name, u.id, by, &gone.sessions);
            }
            if dropped > 0 && !affected.contains(&u.id) {
                affected.push(u.id);
            }
            revoked += dropped;
        }
    }
    // Once per user, however many of their devices went.
    for user in affected {
        state
            .revocations
            .announce(user, crate::services::auth::RevokeCause::DeviceDeleted);
    }
    tracing::info!(
        devices = device_ids.len(),
        revoked,
        "devices deleted (tokens revoked)"
    );
    Ok(HttpResponse::NoContent().finish())
}

/// Why a caller may change a device's options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceOptionsRole {
    Admin,
    /// The caller is signed in on the device.
    Owner,
}

impl DeviceOptionsRole {
    fn label(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Owner => "owner",
        }
    }
}

/// An admin may change any device's options, and a user the options of a
/// device they are signed in on: the person holding the device knows when a
/// format plays badly on it (ADR-0095). Anyone else is refused.
async fn device_options_role(
    state: &AppState,
    user: &AuthUser,
    device_id: &str,
) -> Result<DeviceOptionsRole, actix_web::Error> {
    if user.0.policy.admin {
        return Ok(DeviceOptionsRole::Admin);
    }
    if crate::services::devices::is_signed_in_on(state, user.0.id, device_id)
        .await
        .map_err(error::ErrorInternalServerError)?
    {
        return Ok(DeviceOptionsRole::Owner);
    }
    tracing::info!(
        device.id = device_id,
        by.user = %user.0.name,
        "device options refused: not an admin and not signed in on the device"
    );
    Err(error::ErrorForbidden(
        "only an admin or someone signed in on this device can change it",
    ))
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct DeviceOptionsBody {
    custom_name: Option<String>,
    /// Pharos extension (T130): audio codecs this device must not direct-play,
    /// though its profile claims them. Absent leaves the list as it is; an
    /// empty list clears it.
    no_direct_play_audio_codecs: Option<Vec<String>>,
}

/// `POST /Devices/Options?id={deviceId}` — persist an operator-set display
/// name for a device (shown in the devices list), stored via named_config
/// (`devname:{id}`), and its audio codec deny list
/// (`devaudionodirect:{id}`). Each field is written only when the body
/// carries it; an empty name clears the override.
async fn device_options(
    state: web::Data<AppState>,
    user: AuthUser,
    q: CiQuery<DeviceIdQuery>,
    body: web::Bytes,
) -> Result<impl Responder, actix_web::Error> {
    let device_id =
        q.id.as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| error::ErrorBadRequest("missing id"))?;
    let by = device_options_role(&state, &user, device_id).await?;
    // Only an empty body means "no fields"; a malformed one is refused rather
    // than read as empty and answered 204 as if it had been saved.
    let body: DeviceOptionsBody = if body.iter().all(u8::is_ascii_whitespace) {
        DeviceOptionsBody::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| {
            tracing::info!(device.id = device_id, error = %e, "device options body refused");
            error::ErrorBadRequest(format!("invalid body: {e}"))
        })?
    };
    // The name is shown to everyone who sees the device, and a device id is
    // only the client's claim, so an owner sets sound formats but not the
    // name (ADR-0095). Refused before anything is written.
    if by == DeviceOptionsRole::Owner && body.custom_name.is_some() {
        tracing::info!(
            device.id = device_id,
            by.user = %user.0.name,
            "device name change refused: only an admin names a device"
        );
        return Err(error::ErrorForbidden("only an admin can rename a device"));
    }
    // Validated before anything is written, so a bad list never lands half a body.
    let denied = body
        .no_direct_play_audio_codecs
        .as_deref()
        .map(crate::services::playback::normalise_denied_audio_codecs)
        .transpose()
        .map_err(|e| {
            tracing::info!(device.id = device_id, error = %e, "device audio deny list refused");
            error::ErrorBadRequest(e.to_string())
        })?;
    if let Some(name) = body.custom_name {
        state
            .stores
            .set_named_config(&format!("devname:{device_id}"), name.trim())
            .await
            .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    }
    if let Some(denied) = denied {
        let json = serde_json::to_string(&denied)
            .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
        state
            .stores
            .set_named_config(
                &crate::services::playback::denied_audio_codecs_key(device_id),
                &json,
            )
            .await
            .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
        tracing::info!(
            device.id = device_id,
            by.user = %user.0.name,
            by.role = by.label(),
            denied = ?denied,
            "device audio deny list set"
        );
    }
    Ok(HttpResponse::NoContent().finish())
}

/// `includeSegmentTypes` narrows the response to the segment Types the client
/// has actions configured for (Jellyfin's `MediaSegments` query). Absent or
/// empty → return every segment. `CiQuery` snake_cases the key, so the plain
/// field name binds both the SDK's camelCase and PascalCase forms.
#[derive(serde::Deserialize, Default)]
struct SegmentTypesQuery {
    #[serde(default)]
    include_segment_types: Option<String>,
}

async fn media_segments(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
    q: CiQuery<SegmentTypesQuery>,
) -> Result<HttpResponse, actix_web::Error> {
    let item_id = path.into_inner();
    if let Some(id) = pharos_jellyfin_api::dto::parse_item_id(&item_id) {
        crate::api::jellyfin::require_item_access(&state, &user.0, id, "item").await?;
    }
    let mut items = build_media_segments(&state, &item_id).await;
    // Honour `includeSegmentTypes` (comma-joined). A non-empty allow-list keeps
    // only those Types; an absent/blank param returns everything.
    if let Some(raw) = q.0.include_segment_types.as_deref() {
        let allow: Vec<String> = raw
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if !allow.is_empty() {
            items.retain(|seg| allow.iter().any(|a| *a == seg.kind.to_ascii_lowercase()));
        }
    }
    let total = items.len() as u32;
    Ok(crate::api::jellyfin::wire::query_result(items, total, 0))
}

/// The item's segments in Jellyfin's MediaSegment shape; empty for an id that
/// does not parse or an item that cannot be read.
async fn build_media_segments(
    state: &AppState,
    item_id: &str,
) -> Vec<pharos_jellyfin_api::dto::MediaSegmentDto> {
    use pharos_core::MediaStore;
    use pharos_jellyfin_api::dto::MediaSegmentDto;
    let Some(id) = pharos_jellyfin_api::dto::parse_item_id(item_id) else {
        return Vec::new();
    };
    let Ok(item) = state.stores.get(id).await else {
        return Vec::new();
    };
    crate::services::segments::for_item(state, &item)
        .await
        .into_iter()
        .map(|s| {
            MediaSegmentDto::new(
                item_id,
                &s.key,
                s.start_ms.saturating_mul(10_000),
                s.end_ms.saturating_mul(10_000),
                s.kind,
            )
        })
        .collect()
}

#[cfg(test)]
mod media_segments_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn folder_storage_reports_real_figures_for_existing_dir() {
        // The temp dir exists, so statvfs must succeed and report a real,
        // non-empty backing filesystem (Used + Free > 0). This is what kills
        // the dashboard spinner.
        let dir = std::env::temp_dir();
        let got = folder_storage(Some(&dir), "/nonexistent-fallback")
            .expect("existing dir yields disk figures");
        assert_eq!(got.path, dir.to_string_lossy());
        assert!(
            got.free_space + got.used_space > 0,
            "backing filesystem must report a non-zero total"
        );
    }

    #[test]
    fn folder_storage_falls_back_to_ancestor_for_missing_dir() {
        // A not-yet-created subdir under an existing root still resolves —
        // figures come from the nearest existing ancestor, and Path is the
        // intended (uncreated) dir, exactly like real Jellyfin.
        let missing = std::env::temp_dir().join("pharos-nonexistent-cache-xyz/inner");
        let got = folder_storage(Some(&missing), "/var/lib/pharos/cache")
            .expect("nearest existing ancestor yields figures");
        assert_eq!(got.path, missing.to_string_lossy());
        assert!(got.free_space + got.used_space > 0);
    }

    #[test]
    fn folder_storage_uses_advertised_fallback_when_unconfigured() {
        // `None` configured dir → the advertised default path string is
        // reported (its nearest existing ancestor backs the figures).
        let got = folder_storage(None, "/var/lib/pharos/cache")
            .expect("advertised fallback resolves to an existing ancestor");
        assert_eq!(got.path, "/var/lib/pharos/cache");
    }
}

#[cfg(test)]
mod local_address_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use actix_web::test;

    #[actix_web::test]
    async fn the_advertised_address_follows_the_clients_scheme() {
        // B165 — this is the CONTRACT the reverse proxy in front has to feed.
        // pharos was already reading the header correctly; the angie config
        // overwrote it with its own plaintext `$scheme`, so an HTTPS-only
        // deployment advertised `LocalAddress: http://...` and any client that
        // followed it dropped to plaintext (or was blocked as mixed content).
        // Pin the server half so a regression here is caught in-tree, since the
        // proxy half lives in flake.nix and has no test harness.
        let req = test::TestRequest::default()
            .insert_header(("X-Forwarded-Proto", "https"))
            .insert_header(("Host", "media.example.com"))
            .to_http_request();
        assert_eq!(
            derive_local_address(&req),
            "https://media.example.com",
            "an https client must be told https"
        );

        // No proxy in front: fall back to the connection's own scheme rather
        // than inventing one.
        let req = test::TestRequest::default()
            .insert_header(("Host", "media.example.com"))
            .to_http_request();
        assert_eq!(derive_local_address(&req), "http://media.example.com");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod endpoint_tests {
    use super::*;
    use actix_web::test::TestRequest;

    /// A viewer arriving through the ingress with a public address is NOT in
    /// the network; a LAN address is. Hard-coding `true` made jellyfin-web
    /// apply the home quality profile to WAN viewers (B211).
    #[test]
    fn a_public_forwarded_address_is_outside_the_network() {
        let req = TestRequest::default()
            .insert_header(("X-Forwarded-For", "75.161.182.180"))
            .to_http_request();
        let info = endpoint_info(&req);
        assert!(!info.is_in_network, "a public address is remote");
        assert!(!info.is_local);

        let lan = TestRequest::default()
            .insert_header(("X-Forwarded-For", "192.168.1.23"))
            .to_http_request();
        let info = endpoint_info(&lan);
        assert!(info.is_in_network, "an RFC1918 address is in the network");
        assert!(!info.is_local, "in-network is not the same as on this host");

        let local = TestRequest::default()
            .insert_header(("X-Forwarded-For", "127.0.0.1"))
            .to_http_request();
        let info = endpoint_info(&local);
        assert!(info.is_in_network && info.is_local);
    }

    /// An address we cannot parse is treated as LOCAL, matching PlaybackInfo's
    /// remote-cap rule: never spuriously downgrade a LAN viewer.
    #[test]
    fn an_unparseable_address_is_treated_as_in_network() {
        let req = TestRequest::default()
            .insert_header(("X-Forwarded-For", "not-an-address"))
            .to_http_request();
        assert!(endpoint_info(&req).is_in_network);
    }
}

#[cfg(test)]
mod bitrate_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use actix_web::{test, App};

    #[::core::prelude::v1::test]
    fn the_bitrate_payload_does_not_compress() {
        // B161 — the ONE property this body must have. It used to be
        // `vec![0u8; n]`, which gzips to nothing, so any compressing layer
        // would have made the client measure a link ~1000x faster than it is
        // and pick an unsustainable bitrate. Asserted structurally rather than
        // by running a compressor, so the test needs no new dependency: zeros
        // (and any cheap filler) collapse to a handful of distinct byte values
        // and long runs, and noise does neither.
        let bytes = incompressible(3_000_000);
        assert_eq!(bytes.len(), 3_000_000, "must return exactly what was asked");

        let distinct = bytes
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        assert!(
            distinct > 250,
            "payload must span the byte range, got {distinct} distinct values"
        );

        let longest_run = bytes
            .windows(2)
            .fold((1usize, 1usize), |(best, cur), w| {
                let cur = if w[0] == w[1] { cur + 1 } else { 1 };
                (best.max(cur), cur)
            })
            .0;
        assert!(
            longest_run < 16,
            "payload must not contain long runs, got a run of {longest_run}"
        );
    }

    #[::core::prelude::v1::test]
    fn a_short_bitrate_payload_is_still_exact() {
        // The client divides the count it ASKED for by the elapsed time, so a
        // body that is off by even one byte skews the measurement.
        for n in [0usize, 1, 7, 8, 9, 4095] {
            assert_eq!(incompressible(n).len(), n);
        }
    }

    #[actix_web::test]
    async fn the_bitrate_response_refuses_to_be_encoded() {
        // Belt and braces alongside the incompressible body: an explicit
        // identity encoding tells actix's compressor, angie and any future CDN
        // to leave this response alone.
        let app = test::init_service(
            App::new().route("/playback/bitratetest", web::get().to(bitrate_test)),
        )
        .await;
        let req = test::TestRequest::get()
            .uri("/playback/bitratetest?size=1024")
            .insert_header(("accept-encoding", "gzip, br"))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(
            resp.headers()
                .get(actix_web::http::header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("identity"),
        );
        assert_eq!(test::read_body(resp).await.len(), 1024);
    }
}
