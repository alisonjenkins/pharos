//! Jellyfin admin / dashboard endpoints (T46).
//!
//! Drives the jellyfin-web `/#/dashboard` tree. Every mutation here is
//! gated on `user.policy.admin` (V8/V9). Read-only stubs (ScheduledTasks,
//! Plugins, Logs) return empty arrays so the dashboard renders the empty
//! state rather than throwing on a 404.

use crate::api::jellyfin::ci_query::CiQuery;
use crate::services::auth::{revoke_device, RevokeCause};
use crate::{
    api::jellyfin::{
        auth_extractor::AuthUser,
        dto::{UserDto, UserPolicyDto},
    },
    auth::BuiltinAuth,
    state::AppState,
};
use actix_web::{error, web, HttpResponse, Responder};
use pharos_core::{
    AdminCensus, AuthError, FailedLogins, LyricsFlagStore as _, SecretString, TokenStore, UserId,
    UserPolicy, UserRecord, UserStore,
};
use pharos_store_sqlx::ServerConfigStore;
use serde::Deserialize;
use uuid::Uuid;

pub fn register(cfg: &mut web::ServiceConfig) {
    // T31 lowercase routes; LowercasePath middleware folds PascalCase.
    cfg
        // /Users admin variant — lists everyone, not just the bearer.
        .route("/users", web::get().to(list_users))
        .route("/users/new", web::post().to(create_user))
        .route("/users/{user_id}", web::delete().to(delete_user))
        .route("/users/{user_id}/policy", web::post().to(set_user_policy))
        .route(
            "/users/{user_id}/policy",
            web::patch().to(patch_user_policy),
        )
        .route(
            "/users/{user_id}/password",
            web::post().to(set_user_password),
        )
        // Library admin.
        .route("/library/refresh", web::post().to(library_refresh))
        // Cache surgery (T120) — see `purge_segments`.
        .route("/admin/cache/segments", web::delete().to(purge_segments))
        .route("/admin/cache/quarantine", web::get().to(list_quarantine))
        .route(
            "/admin/cache/quarantine/{name}",
            web::get().to(fetch_quarantined),
        )
        // Container-integrity sweep results — "which files are damaged",
        // not just a count.
        .route("/admin/integrity/damaged", web::get().to(damaged_files))
        .route("/admin/integrity/status", web::get().to(integrity_status))
        .route(
            "/admin/integrity/{id}/recheck",
            web::post().to(integrity_recheck),
        )
        .route("/admin/integrity/deep", web::get().to(deep_checks))
        // Lyrics flags (051 FR-303): what listeners said is wrong, and the
        // admin's dismissal of a song's flags.
        .route("/admin/lyricsflags", web::get().to(lyrics_flags))
        .route(
            "/admin/lyricsflags/{id}/clear",
            web::post().to(clear_lyrics_flags),
        )
        .route(
            "/admin/integrity/{id}/deep",
            web::post().to(deep_check_request),
        )
        .route(
            "/admin/media/duplicates",
            web::get().to(super::duplicates::duplicate_movies),
        )
        // Dashboard empty-stub surfaces.
        .route("/scheduledtasks", web::get().to(scheduled_tasks))
        .route(
            "/scheduledtasks/running/{id}",
            web::post().to(start_scheduled_task),
        )
        .route(
            "/scheduledtasks/running/{id}",
            web::delete().to(stop_scheduled_task),
        )
        .route("/plugins", web::get().to(empty_array))
        .route("/system/logs", web::get().to(system_logs))
        .route("/system/logs/log", web::get().to(system_logs_file))
        .route(
            "/system/activitylog/entries",
            web::get().to(activity_log_entries),
        )
        // POST /System/Configuration persists the branding fields
        // (server_name, login_disclaimer, custom_css) via set_runtime_config
        // (T65); other keys are accepted and ignored. Named sections live at
        // /System/Configuration/{key} and persist via set_named_config (T72).
        .route(
            "/system/configuration",
            web::post().to(post_system_configuration),
        )
        .route(
            "/system/configuration/{key}",
            web::post().to(post_system_configuration_key),
        )
        // T58 phase 3 — API keys. `device_id` doubles as the key id; the
        // raw token string is returned ONCE on creation and never
        // surfaced via list afterwards.
        .route("/auth/keys", web::get().to(list_api_keys))
        .route("/auth/keys", web::post().to(create_api_key))
        .route("/auth/keys/{device_id}", web::delete().to(revoke_api_key));
}

const API_KEY_PREFIX: &str = pharos_core::API_KEY_DEVICE_PREFIX;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
struct CreateApiKeyQuery {
    /// `App` matches jellyfin-web's `/Auth/Keys` form param. Tucks into
    /// the token's `device_id` as `apikey:{app}` so the key shows up
    /// in /Sessions with the app name and is revokable via DELETE
    /// `/Auth/Keys/{device_id}`.
    #[serde(default)]
    app: String,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct ApiKeyDto {
    app_name: String,
    // Jellyfin clients display DateCreated only — they
    // never see the raw token after issuance.
    date_created: String,
    // `device_id` doubles as the stable id for DELETE.
    access_token: &'static str,
    id: String,
}

async fn list_api_keys(
    state: web::Data<AppState>,
    user: AuthUser,
) -> Result<impl Responder, actix_web::Error> {
    require_admin(&user)?;
    let tokens = state
        .stores
        .tokens_for(user.0.id)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let items: Vec<ApiKeyDto> = tokens
        .into_iter()
        .filter(|t| t.device_id.starts_with(API_KEY_PREFIX))
        .map(|t| {
            let app_name = t
                .device_id
                .strip_prefix(API_KEY_PREFIX)
                .unwrap_or(&t.device_id)
                .to_string();
            ApiKeyDto {
                app_name,
                date_created: iso8601_from_unix(t.issued_at_unix_secs),
                access_token: "",
                id: t.device_id,
            }
        })
        .collect();
    let total = items.len() as u32;
    Ok(crate::api::jellyfin::wire::query_result(items, total, 0))
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct CreatedApiKeyDto {
    app_name: String,
    access_token: String,
    id: String,
    date_created: String,
}

async fn create_api_key(
    state: web::Data<AppState>,
    user: AuthUser,
    q: CiQuery<CreateApiKeyQuery>,
) -> Result<impl Responder, actix_web::Error> {
    require_admin(&user)?;
    let app_name = q.app.trim();
    if app_name.is_empty() {
        return Err(error::ErrorBadRequest("App query param required"));
    }
    let device_id = format!("{API_KEY_PREFIX}{app_name}");
    let token = state
        .stores
        .issue(user.0.id, &device_id)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let dto = CreatedApiKeyDto {
        app_name: app_name.to_string(),
        access_token: token.0.expose().to_string(),
        id: device_id,
        date_created: iso8601_from_unix(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
        ),
    };
    Ok(crate::api::jellyfin::wire::json(&dto))
}

async fn revoke_api_key(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> Result<impl Responder, actix_web::Error> {
    require_admin(&user)?;
    let device_id = path.into_inner();
    if !device_id.starts_with(API_KEY_PREFIX) {
        return Err(error::ErrorBadRequest("not an API key id"));
    }
    let dropped = revoke_device(&state, user.0.id, &device_id, RevokeCause::ApiKeyRevoked)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    if dropped == 0 {
        return Err(error::ErrorNotFound("api key not found"));
    }
    Ok(HttpResponse::NoContent().finish())
}

fn iso8601_from_unix(secs: i64) -> String {
    // Reuse the same simple formatter the user_data layer uses — keep
    // chrono out of the binary. Pull in from dto if it's already
    // exposed, else implement inline.
    use crate::api::jellyfin::dto::format_iso8601;
    format_iso8601(secs)
}

async fn empty_array(_user: AuthUser) -> impl Responder {
    let empty: Vec<serde_json::Value> = Vec::new();
    crate::api::jellyfin::wire::json(&empty)
}

/// T74 — `GET /ScheduledTasks`. Advertise pharos's real background jobs as
/// Jellyfin `TaskInfo` descriptors so the dashboard's Scheduled Tasks panel
/// renders them (the panel 404-guards on an empty list). These run on their own
/// schedules (library watch/refresh, the trickplay + subtitle pre-generators)
/// rather than the Jellyfin trigger model, so each is advertised `Idle` with an
/// interval trigger and no manual execution wired yet — enough for the panel to
/// list them; per-task Start/Stop is a later increment.
/// Static identity + copy for one advertised task, independent of its live run
/// state. Zipped with the [`crate::scan_tasks::ScanTasks`] snapshot to build
/// each `TaskInfo`. Order matches [`crate::scan_tasks::ALL_TASK_IDS`].
struct TaskDescriptor {
    id: &'static str,
    key: &'static str,
    name: &'static str,
    description: &'static str,
    category: &'static str,
}

const TASK_DESCRIPTORS: [TaskDescriptor; 3] = [
    TaskDescriptor {
        id: crate::scan_tasks::TASK_REFRESH_LIBRARY,
        key: "RefreshLibrary",
        name: "Scan Media Library",
        description: "Walks the media roots and updates the catalogue (incremental by (mtime,size) + probe schema version).",
        category: "Library",
    },
    TaskDescriptor {
        id: crate::scan_tasks::TASK_TRICKPLAY,
        key: "TrickplayImages",
        name: "Generate Trickplay Images",
        description: "Pre-generates scrub-preview sprite sheets for video items.",
        category: "Library",
    },
    TaskDescriptor {
        id: crate::scan_tasks::TASK_EXTRACT_SUBTITLES,
        key: "ExtractSubtitles",
        name: "Extract Subtitles",
        description: "Pre-extracts embedded text subtitle tracks to the subtitle cache for fast delivery.",
        category: "Library",
    },
];

/// Jellyfin `TaskResult` (a task's `LastExecutionResult`). `StartTimeUtc` /
/// `EndTimeUtc` / `Status` are the fields jellyfin-web reads.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct TaskResultDto {
    start_time_utc: String,
    end_time_utc: String,
    status: &'static str,
    name: &'static str,
    key: &'static str,
    id: &'static str,
    error_message: Option<String>,
    long_error_message: Option<String>,
}

/// Jellyfin `TaskInfo`. `State` + `CurrentProgressPercentage` drive the live
/// scan bar; both progress and `LastExecutionResult` are always present (null
/// when absent) to match Jellyfin, which never omits them.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct TaskInfoDto {
    name: &'static str,
    state: &'static str,
    id: &'static str,
    key: &'static str,
    description: &'static str,
    category: &'static str,
    is_hidden: bool,
    is_enabled: bool,
    current_progress_percentage: Option<f64>,
    last_execution_result: Option<TaskResultDto>,
    triggers: &'static [()],
}

/// Build the live `TaskInfo[]` payload shared by `GET /ScheduledTasks` and the
/// `ScheduledTasksInfo` socket push: each static descriptor merged with the
/// task's current run-state from [`AppState::scan_tasks`].
pub(crate) fn task_info_json(state: &AppState) -> Vec<serde_json::Value> {
    let snaps = state.scan_tasks.snapshot();
    TASK_DESCRIPTORS
        .iter()
        .map(|d| {
            let snap = snaps.iter().find(|s| s.id == d.id);
            let state_str = snap.map_or("Idle", |s| s.state.as_wire());
            let progress = snap.and_then(|s| s.progress);
            let last = snap.and_then(|s| s.last).map(|l| TaskResultDto {
                start_time_utc: pharos_jellyfin_api::dto::format_iso8601_ms(l.start_ms),
                end_time_utc: pharos_jellyfin_api::dto::format_iso8601_ms(l.end_ms),
                status: l.status.as_wire(),
                name: d.name,
                key: d.key,
                id: d.id,
                error_message: None,
                long_error_message: None,
            });
            let dto = TaskInfoDto {
                name: d.name,
                state: state_str,
                id: d.id,
                key: d.key,
                description: d.description,
                category: d.category,
                is_hidden: false,
                is_enabled: true,
                current_progress_percentage: progress,
                last_execution_result: last,
                triggers: &[],
            };
            serde_json::to_value(dto).unwrap_or(serde_json::Value::Null)
        })
        .collect()
}

/// `GET /ScheduledTasks` — the dashboard's Scheduled Tasks panel + the "Scan All
/// Libraries" button (which finds `Key == RefreshLibrary` here, then starts it
/// via `POST /ScheduledTasks/Running/{id}`). Reports each task's live `State` +
/// `CurrentProgressPercentage`. The `isHidden` query filter is accepted and
/// ignored — no task pharos advertises is hidden.
async fn scheduled_tasks(
    state: web::Data<AppState>,
    user: AuthUser,
) -> Result<impl Responder, actix_web::Error> {
    require_admin(&user)?;
    Ok(crate::api::jellyfin::wire::json(&task_info_json(&state)))
}

/// `POST /ScheduledTasks/Running/{taskId}` — start a task. jellyfin-web posts
/// the `Id` it read from `GET /ScheduledTasks`. Only `RefreshLibrary` is
/// startable on demand (it kicks a full-library scan that drives the task bar);
/// the pre-generators run on their own schedule, so starting them is a no-op
/// 204. An unknown id is a 404.
async fn start_scheduled_task(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> Result<impl Responder, actix_web::Error> {
    require_admin(&user)?;
    let id = path.into_inner();
    match id.as_str() {
        crate::scan_tasks::TASK_REFRESH_LIBRARY => {
            let state = state.into_inner();
            let roots = state.media_roots.clone();
            tracing::info!(roots = roots.len(), "scheduled task start: RefreshLibrary");
            crate::api::jellyfin::items::spawn_scan_tracked(state, roots, false, None);
            Ok(HttpResponse::NoContent().finish())
        }
        crate::scan_tasks::TASK_TRICKPLAY | crate::scan_tasks::TASK_EXTRACT_SUBTITLES => {
            Ok(HttpResponse::NoContent().finish())
        }
        _ => Err(error::ErrorNotFound("unknown task")),
    }
}

/// `DELETE /ScheduledTasks/Running/{taskId}` — request cancellation of a running
/// task. Flips it to `Cancelling`; a running scan stops after its current root.
async fn stop_scheduled_task(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> Result<impl Responder, actix_web::Error> {
    require_admin(&user)?;
    let id = path.into_inner();
    let signalled = state.scan_tasks.request_cancel(&id);
    tracing::info!(task = %id, signalled, "scheduled task stop requested");
    Ok(HttpResponse::NoContent().finish())
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case", default)]
struct ActivityLogQuery {
    start_index: Option<usize>,
    limit: Option<usize>,
}

/// T73 — `GET /System/ActivityLog/Entries`. Serves the in-memory activity ring
/// buffer (logins etc.) in Jellyfin's `ActivityLogEntryQueryResult` shape so the
/// dashboard Activity panel renders real events instead of a permanent blank.
async fn activity_log_entries(
    state: web::Data<AppState>,
    user: AuthUser,
    q: CiQuery<ActivityLogQuery>,
) -> Result<impl Responder, actix_web::Error> {
    require_admin(&user)?;
    let start = q.start_index.unwrap_or(0);
    let limit = q.limit.unwrap_or(100).min(1000);
    let (total, items) = state.activity_entries(start, limit);
    Ok(crate::api::jellyfin::wire::query_result(
        items,
        total as u32,
        start as u32,
    ))
}

/// Jellyfin `GET /Users` filters: `isHidden` / `isDisabled` keep only users
/// whose flag equals the value; absent means no filtering (V580).
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ListUsersQuery {
    #[serde(alias = "IsHidden", alias = "ishidden")]
    is_hidden: Option<bool>,
    #[serde(alias = "IsDisabled", alias = "isdisabled")]
    is_disabled: Option<bool>,
}

async fn list_users(
    state: web::Data<AppState>,
    user: AuthUser,
    q: web::Query<ListUsersQuery>,
) -> Result<impl Responder, actix_web::Error> {
    require_admin(&user)?;
    let users = state
        .stores
        .list()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let mut tags = crate::avatar::tags(&state.stores).await;
    let dtos: Vec<UserDto> = users
        .into_iter()
        .filter(|u| q.is_hidden.is_none_or(|want| u.policy.is_hidden == want))
        .filter(|u| {
            q.is_disabled
                .is_none_or(|want| u.policy.is_disabled == want)
        })
        .map(|u| {
            let user = u.into_user();
            let mut dto = UserDto::from_domain(&user, &state.server_id);
            dto.primary_image_tag = tags.remove(&user.id);
            dto
        })
        .collect();
    Ok(crate::api::jellyfin::wire::json(&dtos))
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct CreateUserBody {
    name: String,
    #[serde(default)]
    password: Option<String>,
}

// V8: redact the password field in Debug output.
impl std::fmt::Debug for CreateUserBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreateUserBody")
            .field("name", &self.name)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

async fn create_user(
    state: web::Data<AppState>,
    user: AuthUser,
    body: web::Json<CreateUserBody>,
) -> Result<impl Responder, actix_web::Error> {
    require_admin(&user)?;
    let body = body.into_inner();
    if body.name.trim().is_empty() {
        return Err(error::ErrorBadRequest("name required"));
    }
    let password = match body.password {
        Some(p) if !p.is_empty() => SecretString::new(p),
        _ => {
            tracing::warn!(
                admin = %user.0.id,
                reason = "empty password",
                "user create refused"
            );
            return Err(error::ErrorBadRequest("a password is required"));
        }
    };
    let auth = BuiltinAuth::new(state.stores.clone());
    let hash = auth
        .hash_password_off_worker(&password)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let record = UserRecord {
        id: UserId::new(),
        name: body.name,
        password_hash: hash,
        policy: UserPolicy::default(),
    };
    match state.stores.create(record.clone()).await {
        Ok(()) => {}
        Err(AuthError::Conflict) => return Err(error::ErrorConflict("name taken")),
        Err(e) => return Err(error::ErrorInternalServerError(e.to_string())),
    }
    crate::api::jellyfin::user_prefs::seed_default_configuration(
        &state.stores,
        &state.user_defaults,
        record.id,
    )
    .await;
    let dto = UserDto::from_domain(&record.into_user(), &state.server_id);
    state.notify_library_changed();
    Ok(crate::api::jellyfin::wire::json(&dto))
}

async fn delete_user(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> Result<impl Responder, actix_web::Error> {
    require_admin(&user)?;
    let target = parse_user_id(&path.into_inner())?;
    // Refuse to nuke the admin who's logged in — losing the only
    // admin would brick the dashboard.
    if target == user.0.id {
        return Err(error::ErrorBadRequest("cannot delete self"));
    }
    // The last-admin check runs inside the store's admin-wide lock, so two
    // admins deleting each other at once cannot both pass it (V1603).
    let deleted = state
        .stores
        .delete_checked(target, |stored, census| {
            if removes_last_admin(stored, None, census) {
                return Err(PatchError::LastAdmin);
            }
            Ok(())
        })
        .await;
    match deleted {
        Ok(()) => {
            state.revocations.announce(target, RevokeCause::UserDeleted);
            Ok(HttpResponse::NoContent().finish())
        }
        Err(e) => Err(policy_write_refused(&user, target, "delete", &[], e)),
    }
}

/// `POST /Users/{id}/Policy` — Jellyfin's whole-policy replace: every field
/// the body leaves out takes its default. jellyfin-web sends the whole policy.
async fn set_user_policy(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
    body: web::Json<UserPolicyDto>,
) -> Result<impl Responder, actix_web::Error> {
    require_admin(&user)?;
    let target = parse_user_id(&path.into_inner())?;
    let policy = body.to_domain();
    // An admin saving an enabled user starts them from a clean count (V577);
    // otherwise the next typo would lock a re-enabled user out again. The
    // reset is idempotent, so it does not depend on reading the old state.
    // The reset rides in the policy write, so a 204 means both landed.
    let logins = if policy.is_disabled {
        FailedLogins::Keep
    } else {
        FailedLogins::Reset
    };
    // A whole replace, but through `update_policy` so the last-admin check
    // shares the store's admin-wide lock with every PATCH and delete (V1603).
    let written = state
        .stores
        .update_policy(target, logins, |current, census| {
            if removes_last_admin(&current, Some(&policy), census) {
                return Err(PatchError::LastAdmin);
            }
            Ok(policy)
        })
        .await;
    match written {
        Ok(_) => Ok(policy_written(&state, target)),
        Err(e) => Err(policy_write_refused(&user, target, "replace", &[], e)),
    }
}

/// Optional PATCH key (a pharos extension, not stored): the rating label the
/// admin picked for the `MaxParentalRating` score sent beside it. Jellyfin
/// clients send only the score and are not checked.
const RATING_LABEL_KEY: &str = "PharosMaxParentalRatingLabel";

/// Optional PATCH key (a pharos extension, not stored): every rating label
/// the picked option showed for the score. Manage shows ratings that share a
/// score as one option and sends all of them, so a secondary label that has
/// since moved is caught too (V1603). Checked alongside [`RATING_LABEL_KEY`]
/// when both come.
const RATING_LABELS_KEY: &str = "PharosMaxParentalRatingLabels";

/// The labels a patch names under [`RATING_LABEL_KEY`] (a string) and
/// [`RATING_LABELS_KEY`] (a non-empty list of strings); 400 when either is
/// malformed.
fn rating_labels(
    label: Option<&serde_json::Value>,
    labels: Option<&serde_json::Value>,
) -> Result<Vec<String>, actix_web::Error> {
    let mut out = Vec::new();
    if let Some(label) = label {
        let Some(label) = label.as_str() else {
            return Err(error::ErrorBadRequest(format!(
                "{RATING_LABEL_KEY} is a rating name"
            )));
        };
        out.push(label.to_string());
    }
    if let Some(labels) = labels {
        let list = labels.as_array().filter(|l| !l.is_empty()).and_then(|l| {
            l.iter()
                .map(|v| v.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
        });
        let Some(list) = list else {
            return Err(error::ErrorBadRequest(format!(
                "{RATING_LABELS_KEY} is a non-empty list of rating names"
            )));
        };
        out.extend(list);
    }
    Ok(out)
}

/// A limit picked as a rating option must still mean every label the option
/// showed: the rating table can change on a restart while an editor holds
/// the old one, and a stale score would then admit, or hide, other titles
/// than the labels shown (V1603). Refuses 409 naming the first label whose
/// current score is not `sent` (or that the table no longer has), 400 when
/// there is no score beside the labels.
fn check_rating_labels(
    state: &AppState,
    user: &AuthUser,
    target: UserId,
    labels: &[String],
    sent: Option<&serde_json::Value>,
) -> Result<(), actix_web::Error> {
    let Some(sent) = sent.and_then(serde_json::Value::as_i64) else {
        return Err(error::ErrorBadRequest(format!(
            "{RATING_LABELS_KEY} goes with a MaxParentalRating score"
        )));
    };
    for label in labels {
        let current = state.parental_ratings.score_of(label);
        if current.map(i64::from) == Some(sent) {
            continue;
        }
        let reason = match current {
            Some(now) => format!("rating {label} now scores {now}, not {sent}"),
            None => format!("rating {label} is no longer in the server's rating table"),
        };
        tracing::warn!(
            admin = %user.0.name, user.id = %target, label, ?labels, sent, ?current, %reason,
            "age limit refused: the rating table changed"
        );
        return Err(error::ErrorConflict(format!(
            "{reason}; reload the rating list and pick the limit again"
        )));
    }
    Ok(())
}

/// Why a guarded user write failed inside the store's transaction.
enum PatchError {
    Store(AuthError),
    /// The patch itself is wrong: 400.
    Invalid(String),
    /// The write would leave no enabled administrator: 400.
    LastAdmin,
    /// The stored policy could not be turned into its wire shape: 500.
    Internal(String),
}

/// Refusal text for a write that would leave no enabled administrator.
const LAST_ADMIN: &str = "cannot remove the last enabled administrator";

/// Whether writing `after` over `before` (`None`: deleting the account)
/// takes away the last enabled administrator: `before` is one, `after` is
/// not, and the census, counted under the store's admin-wide lock, finds no
/// other. Disabled admins do not count: they cannot sign in (V1603).
fn removes_last_admin(
    before: &UserPolicy,
    after: Option<&UserPolicy>,
    census: AdminCensus,
) -> bool {
    before.is_enabled_admin()
        && !after.is_some_and(UserPolicy::is_enabled_admin)
        && census.other_enabled_admins == 0
}

/// Map a failed guarded write to its response, and log why (`op`: replace,
/// patch or delete; `fields`: what a patch named), the reason carrying the
/// store's own words.
fn policy_write_refused(
    user: &AuthUser,
    target: UserId,
    op: &'static str,
    fields: &[&String],
    e: PatchError,
) -> actix_web::Error {
    let (err, reason) = match e {
        PatchError::Store(AuthError::UserNotFound) => (
            error::ErrorNotFound("user not found"),
            "user not found".to_string(),
        ),
        PatchError::Invalid(r) => (error::ErrorBadRequest(r.clone()), r),
        PatchError::LastAdmin => (error::ErrorBadRequest(LAST_ADMIN), LAST_ADMIN.to_string()),
        PatchError::Store(e) => {
            let r = e.to_string();
            (error::ErrorInternalServerError(r.clone()), r)
        }
        PatchError::Internal(r) => (error::ErrorInternalServerError(r.clone()), r),
    };
    tracing::warn!(
        admin = %user.0.name, user.id = %target, op, ?fields, %reason,
        "user write refused"
    );
    err
}

impl From<AuthError> for PatchError {
    fn from(e: AuthError) -> Self {
        Self::Store(e)
    }
}

/// Apply the named `patch` fields (PascalCase wire names) to `current`;
/// every other field keeps its value.
fn merge_policy_patch(
    current: &UserPolicy,
    patch: &serde_json::Map<String, serde_json::Value>,
) -> Result<UserPolicy, PatchError> {
    let mut merged = serde_json::to_value(UserPolicyDto::from_domain(current))
        .map_err(|e| PatchError::Internal(e.to_string()))?;
    let Some(fields) = merged.as_object_mut() else {
        return Err(PatchError::Internal("policy is not an object".into()));
    };
    for (key, value) in patch {
        if !fields.contains_key(key) {
            return Err(PatchError::Invalid(format!("unknown policy field {key}")));
        }
        // A projection-only key (fixed, or derived from IsAdministrator)
        // would be dropped by `to_domain` and answer 204 for nothing.
        if !UserPolicyDto::PERSISTED_FIELDS.contains(&key.as_str()) {
            return Err(PatchError::Invalid(format!(
                "policy field {key} is not stored by this server"
            )));
        }
        fields.insert(key.clone(), value.clone());
    }
    let dto: UserPolicyDto = serde_json::from_value(merged)
        .map_err(|e| PatchError::Invalid(format!("policy patch: {e}")))?;
    Ok(dto.to_domain())
}

/// `PATCH /Users/{id}/Policy` — a pharos extension (spec 051 FR-903, V1603):
/// the body names only the policy fields to change, in the same PascalCase
/// shape as the POST; every other field keeps its stored value. Manage sends
/// one field per control, so a save never replays a companion field it read
/// earlier (B1590). The merge runs inside the store's row lock
/// ([`UserStore::update_policy`]), so a concurrent patch from another
/// replica, or the lockout's `disable_user`, is never overwritten: a patch
/// that does not name `IsDisabled` cannot re-enable a locked account. An
/// unknown field, or one pharos only projects and does not store
/// ([`UserPolicyDto::PERSISTED_FIELDS`]), is refused (400) naming it, as it
/// would otherwise change nothing and answer 204. A `MaxParentalRating` may
/// come with `PharosMaxParentalRatingLabels`, every label the picked option
/// showed (or the older single `PharosMaxParentalRatingLabel`): any label
/// that no longer has that score is refused (409). A patch that would leave no enabled administrator is
/// refused (400), checked inside the same transaction (V1603). The
/// failed-login count resets only when the patch itself enables the account,
/// in the same store write as the policy (V577).
async fn patch_user_policy(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
    body: web::Json<serde_json::Value>,
) -> Result<impl Responder, actix_web::Error> {
    require_admin(&user)?;
    let target = parse_user_id(&path.into_inner())?;
    let Some(patch) = body.as_object() else {
        return Err(error::ErrorBadRequest("a policy patch is a JSON object"));
    };
    let mut patch = patch.clone();
    let label = patch.remove(RATING_LABEL_KEY);
    let labels = patch.remove(RATING_LABELS_KEY);
    if label.is_some() || labels.is_some() {
        let picked = rating_labels(label.as_ref(), labels.as_ref())?;
        check_rating_labels(
            &state,
            &user,
            target,
            &picked,
            patch.get("MaxParentalRating"),
        )?;
    }
    let patch = &patch;
    // Only a patch that itself enables the account starts it from a clean
    // count, written in the same transaction as the policy (V577).
    let logins = if patch.get("IsDisabled") == Some(&serde_json::Value::Bool(false)) {
        FailedLogins::Reset
    } else {
        FailedLogins::Keep
    };
    let fields = patch.keys().collect::<Vec<_>>();
    match state
        .stores
        .update_policy(target, logins, |current, census| {
            let merged = merge_policy_patch(&current, patch)?;
            if removes_last_admin(&current, Some(&merged), census) {
                return Err(PatchError::LastAdmin);
            }
            Ok(merged)
        })
        .await
    {
        Ok(_) => {
            tracing::info!(
                admin = %user.0.name, user.id = %target, ?fields,
                "policy patched"
            );
            Ok(policy_written(&state, target))
        }
        Err(e) => Err(policy_write_refused(&user, target, "patch", &fields, e)),
    }
}

/// After a stored policy write (which already reset the failed-login count
/// when it enabled the account, V577): tell `target`'s open native
/// connections to re-check (it may now be disabled).
fn policy_written(state: &AppState, target: UserId) -> HttpResponse {
    state
        .revocations
        .announce(target, RevokeCause::PolicyChanged);
    HttpResponse::NoContent().finish()
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct SetPasswordBody {
    #[serde(default)]
    new_pw: String,
    /// Jellyfin's UI sends `CurrentPw`. Required on a self
    /// password change; admins changing someone else's password
    /// can omit it.
    #[serde(default)]
    current_pw: String,
    #[serde(default)]
    reset_password: bool,
}

// V8: redact both password fields. Reset flag is fine to show.
impl std::fmt::Debug for SetPasswordBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetPasswordBody")
            .field("new_pw", &"<redacted>")
            .field("current_pw", &"<redacted>")
            .field("reset_password", &self.reset_password)
            .finish()
    }
}

async fn set_user_password(
    state: web::Data<AppState>,
    req: actix_web::HttpRequest,
    user: AuthUser,
    path: web::Path<String>,
    body: web::Json<SetPasswordBody>,
) -> Result<impl Responder, actix_web::Error> {
    let target = parse_user_id(&path.into_inner())?;
    let ip = crate::client_ip::client_ip(&req, &state.trusted_proxies);
    let token = super::auth_extractor::extract_token(&req);
    change_password(
        &state,
        &user,
        target,
        body.into_inner(),
        ip,
        token.as_deref(),
    )
    .await
}

/// Optional `userId` query on the self-service endpoints. Absent means the
/// bearer; naming someone else needs admin.
#[derive(Deserialize, Default)]
pub(super) struct TargetUserQuery {
    #[serde(default)]
    pub(super) user_id: Option<String>,
}

/// `POST /Users/Password` (Jellyfin 10.11/12 SDK `updateUserPassword`):
/// the bearer changes their own password; `userId` is optional.
pub(super) async fn set_own_password(
    state: web::Data<AppState>,
    req: actix_web::HttpRequest,
    user: AuthUser,
    q: CiQuery<TargetUserQuery>,
    body: web::Json<SetPasswordBody>,
) -> Result<impl Responder, actix_web::Error> {
    let target = match q.user_id.as_deref() {
        Some(raw) => parse_user_id(raw)?,
        None => user.0.id,
    };
    let ip = crate::client_ip::client_ip(&req, &state.trusted_proxies);
    let token = super::auth_extractor::extract_token(&req);
    change_password(
        &state,
        &user,
        target,
        body.into_inner(),
        ip,
        token.as_deref(),
    )
    .await
}

async fn change_password(
    state: &AppState,
    user: &AuthUser,
    target: UserId,
    body: SetPasswordBody,
    client_ip: std::net::IpAddr,
    request_token: Option<&str>,
) -> Result<HttpResponse, actix_web::Error> {
    // Either the bearer is the target, or the bearer is admin.
    let is_self = target == user.0.id;
    if !is_self && !user.0.policy.admin {
        return Err(error::ErrorForbidden("admin required"));
    }
    // V211: validate before the CurrentPw check so a malformed request
    // does not spend a login-throttle attempt. Jellyfin's ResetPassword
    // sets an empty password, which is never allowed, so it is refused.
    let refusal = if body.reset_password {
        Some((
            "reset to empty",
            "reset to an empty password is not supported; set a new password",
        ))
    } else if body.new_pw.is_empty() {
        Some(("empty password", "a password is required"))
    } else {
        None
    };
    if let Some((reason, message)) = refusal {
        tracing::warn!(
            by = %user.0.id,
            target = %target,
            is_self,
            reason,
            "password change refused"
        );
        return Err(error::ErrorBadRequest(message));
    }
    // V8: a stolen session token must NOT be enough to change a
    // user's password. Self-change requires CurrentPw to match the
    // existing hash. An admin changing someone else's password skips
    // this, as in Jellyfin's admin flow.
    let auth = BuiltinAuth::new(state.stores.clone());
    let must_verify_current = is_self;
    if must_verify_current {
        // V174: a stolen bearer must not buy unthrottled guesses at the
        // account's password through this check.
        let current = SecretString::new(body.current_pw.clone());
        state
            .login_throttle
            .verify_recheck(&auth, &user.0.name, &current, client_ip)
            .await
            .map_err(|r| super::users::login_refused(r, "current password mismatch"))?;
    }
    let hash = auth
        .hash_password_off_worker(&SecretString::new(body.new_pw))
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    // Atomic single-UPDATE password swap. The previous delete+create
    // path could irreversibly destroy the account (+ cascaded tokens /
    // user_data) if the re-create failed for any reason — a routine
    // password change must never be able to lose a user.
    state
        .stores
        .set_password(target, hash)
        .await
        .map_err(|e| match e {
            AuthError::UserNotFound => error::ErrorNotFound("user not found"),
            other => error::ErrorInternalServerError(other.to_string()),
        })?;
    // B235: the old password may be in a thief's hands, and so may the
    // sessions made with it. Jellyfin's UpdateUserPassword keeps only the
    // request's own token; an admin resetting someone else holds a token that
    // is not the target's, so all of the target's go.
    let keep = if is_self { request_token } else { None };
    crate::services::auth::revoke_other_tokens(
        state,
        target,
        keep,
        crate::services::auth::RevokeCause::PasswordChanged,
    )
    .await
    .map_err(|e| {
        // The new password is already stored; say so, so the client does
        // not retry with the old one. A retry with the new one re-runs the
        // revoke.
        tracing::error!(
            user.id = %target.0.simple(),
            error = %e,
            "password changed but other sessions were not revoked"
        );
        error::ErrorInternalServerError(
            "password changed, but signing out other sessions failed; retry with the new password",
        )
    })?;
    Ok(HttpResponse::NoContent().finish())
}

/// `DELETE /Admin/Cache/Segments?itemId=&from=&to=` — take an item's cached
/// segments over a time range out of service (T120).
///
/// Exists because on 2026-08-16 the only way to remove one bad segment was to
/// run a busybox pod against the cache PVC and `rm` the file by hand: a live
/// infrastructure mutation, needing per-command approval, with a shell inside
/// the data directory of a running server. That was done three times in one
/// evening.
///
/// `from`/`to` are SECONDS into the item, converted here against the item's own
/// grid — every by-hand purge so far began by re-deriving `floor(seconds / 6)`,
/// and the caller should not have to know the grid to name a timestamp a viewer
/// reported. Both ends inclusive; `to` omitted means "just the segment
/// containing `from`".
///
/// The bytes are QUARANTINED rather than deleted (T118): a purge that destroys
/// its own evidence is why three occurrences produced no artefact to examine.
///
/// Admin-gated, because a purge is a denial-of-service primitive against the
/// server's own cache — everything it removes must be re-encoded on demand.
// Plain snake_case fields: `CiQuery` normalises every incoming key to
// snake_case before parsing, so `itemId`, `ItemId` and `item_id` all bind —
// and a `camelCase` rename here would match NONE of them (B18's shape).
#[derive(Debug, Deserialize)]
struct PurgeSegmentsQuery {
    item_id: u64,
    from: f64,
    to: Option<f64>,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct PurgeSegmentsResultDto {
    item_id: u64,
    first_index: u32,
    last_index: u32,
    quarantined: Vec<String>,
    failed: usize,
    /// The item's new cache epoch. Reported so a caller can confirm that
    /// clients were actually told to let go, not just that bytes were moved.
    cache_epoch: u32,
    /// The item's cached audio sessions that were dropped, whatever the range.
    audio_dropped: Vec<String>,
    /// Audio sessions that could not be dropped, each with its error. Not
    /// empty means the purge is incomplete: those may still be served.
    audio_failed: Vec<String>,
}

async fn purge_segments(
    state: web::Data<AppState>,
    user: AuthUser,
    q: CiQuery<PurgeSegmentsQuery>,
) -> Result<impl Responder, actix_web::Error> {
    require_admin(&user)?;
    let Some(cache) = state.hls.as_ref() else {
        return Err(error::ErrorServiceUnavailable("no HLS segment cache"));
    };
    // Fully qualified: `Stores` implements both `UserStore` and `MediaStore`,
    // and bare `.get` resolves to the user one.
    let item = pharos_core::MediaStore::get(&state.stores, q.item_id)
        .await
        .map_err(|e| match e {
            // An unknown item is the caller's mistake, not the server's: a
            // mistyped id answered 500 would read as "the purge broke".
            pharos_core::DomainError::NotFound(_) => error::ErrorNotFound(e.to_string()),
            other => error::ErrorInternalServerError(other.to_string()),
        })?;
    let duration_secs =
        item.probe
            .duration_ms
            .ok_or_else(|| error::ErrorBadRequest("item has no known duration"))? as f64
            / 1000.0;
    let grid = pharos_core::SegmentGrid::new(duration_secs, item.probe.frame_rate_mille);

    // Resolving BOTH ends against the grid is what makes the caller's units
    // seconds rather than indices. A timestamp past the end is a caller error,
    // not something to clamp silently: clamping would purge the tail on a typo.
    let first = grid
        .resolve(q.from)
        .ok_or_else(|| error::ErrorBadRequest("`from` is outside the item"))?;
    let last = match q.to {
        Some(to) if to < q.from => {
            return Err(error::ErrorBadRequest("`to` precedes `from`"));
        }
        Some(to) => grid
            .resolve(to)
            .ok_or_else(|| error::ErrorBadRequest("`to` is outside the item"))?,
        None => first,
    };

    let report = cache
        .quarantine_segments(q.item_id, first.get()..=last.get())
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;

    // Removing the bytes is only half a purge. Segments go out `immutable`, so
    // a client that already holds the bad ones keeps serving them from its own
    // disk no matter what happens here — on 2026-08-16 five segments were
    // deleted server-side and the viewer still could not play the timestamp
    // until she disabled her browser cache. Bumping the epoch changes every
    // segment URL for this item, which is the only thing that makes a client
    // let go (T121).
    // An audio session spans the whole title, so the range does not apply to
    // it; the epoch bump below moves its URLs too.
    let audio = cache.drop_item_audio(q.item_id).await;
    let epoch = cache.bump_item_epoch(q.item_id);

    Ok(web::Json(PurgeSegmentsResultDto {
        item_id: q.item_id,
        first_index: first.get(),
        last_index: last.get(),
        quarantined: report.quarantined,
        failed: report.failed,
        cache_epoch: epoch,
        audio_dropped: audio.dropped,
        audio_failed: audio.failed,
    }))
}

/// `GET /Admin/Cache/Quarantine` — what the purge is currently holding (T123).
///
/// A purge retains the bytes (T118) so the next occurrence leaves something to
/// probe. Without these two routes the only way to READ them is a debug pod
/// mounting the cache PVC — done twice on 2026-08-16, once for the segments and
/// once for their provenance — which is exactly the cluster surgery T120 was
/// written to remove. The purge half was automated; the half performed under
/// time pressure was not.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct QuarantineEntryDto {
    name: String,
    size_bytes: u64,
    age_seconds: u64,
}

async fn list_quarantine(
    state: web::Data<AppState>,
    user: AuthUser,
) -> Result<impl Responder, actix_web::Error> {
    require_admin(&user)?;
    let Some(cache) = state.hls.as_ref() else {
        return Err(error::ErrorServiceUnavailable("no HLS segment cache"));
    };
    let items: Vec<QuarantineEntryDto> = cache
        .quarantined()
        .into_iter()
        .map(|(name, size_bytes, age_seconds)| QuarantineEntryDto {
            name,
            size_bytes,
            age_seconds,
        })
        .collect();
    Ok(web::Json(items))
}

/// `GET /Admin/Cache/Quarantine/{name}` — stream one retained artefact.
///
/// Serves the raw bytes so they can be probed off the volume. `name` is a bare
/// file name; the cache refuses anything with a path component, because this
/// route is reachable over HTTP and the cache root sits beside the media
/// library.
async fn fetch_quarantined(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> Result<HttpResponse, actix_web::Error> {
    require_admin(&user)?;
    let Some(cache) = state.hls.as_ref() else {
        return Err(error::ErrorServiceUnavailable("no HLS segment cache"));
    };
    let name = path.into_inner();
    let Some(p) = cache.quarantined_path(&name) else {
        return Err(error::ErrorNotFound("no such quarantined artefact"));
    };
    let bytes = tokio::fs::read(&p)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    Ok(HttpResponse::Ok()
        .content_type("application/octet-stream")
        .body(bytes))
}

/// `GET /admin/integrity/damaged` — every file the whole-file container
/// integrity sweep (`integrity_backfill`) has verdicted damaged, with WHICH
/// file, not just a count.
///
/// The sweep already logs a summary line and increments a metric per pass —
/// "N files damaged" — but naming the count without naming the files is
/// exactly the shape this project's own §"Expose the cause" discipline
/// exists to forbid: an operator who wants to know WHICH episode is rotting
/// had no route to ask, only a debug pod against the cache PVC (the same
/// gap T120/T123 closed for segment quarantine). `IntegrityMemo::damaged`
/// already holds the answer; this is the one place it was never read.
///
/// A memo entry whose id no longer resolves in the media store (the file was
/// removed/re-scanned away since the verdict was recorded) still appears,
/// with `path: null` — a deleted row must not hide a damaged verdict; the
/// operator still needs to know SOMETHING was wrong even if it is gone now.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct DamagedFileDto {
    /// Stringified: a `u64` media id can exceed `Number.MAX_SAFE_INTEGER`
    /// and jellyfin-web's own DTOs already carry ids as strings for exactly
    /// this reason (see `wire_id`/`item_id` throughout `items.rs`).
    media_id: String,
    /// `Path` is `None` when the id no longer resolves in the media store —
    /// see this function's doc comment. Never used to drop the entry.
    #[serde(flatten)]
    file: FileNaming,
    verdict: &'static str,
    first_fault: Option<String>,
    first_fault_ms: Option<u64>,
    demux_errors: u64,
    corrupt_packets: u64,
    read_errors: u64,
    scanned_ms: u64,
    declared_ms: Option<u64>,
    /// Where in the media the damage is, merged into spans.
    ranges: Vec<DamageRangeDto>,
    /// Gaps and clicks the sound check heard in a song or audiobook (spec
    /// 050); 0 for anything else.
    sound_gaps: u64,
    sound_clicks: u64,
    /// Unix seconds. `None` for a verdict recorded before the memo kept it.
    checked_at: Option<i64>,
    /// An admin asked for a re-read and the new verdict is not in yet.
    recheck_pending: bool,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct DamageRangeDto {
    start_ms: u64,
    end_ms: u64,
}

/// What a person calls a file, so an admin list reads "Series · S01E02 ·
/// Name" rather than a path. Every field is `None` when the row is gone.
#[derive(Debug, Default, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct FileNaming {
    path: Option<String>,
    kind: Option<&'static str>,
    name: Option<String>,
    series_name: Option<String>,
    season_number: Option<u32>,
    episode_number: Option<u32>,
}

impl FileNaming {
    fn of(item: Option<&pharos_core::MediaItem>) -> Self {
        let Some(item) = item else {
            return Self::default();
        };
        let series = item.series.as_ref();
        Self {
            path: Some(item.path.to_string_lossy().into_owned()),
            kind: Some(item.kind.as_str()),
            name: Some(item.title.clone()),
            series_name: series.map(|s| s.series_name.clone()),
            season_number: series.and_then(|s| s.season_number),
            episode_number: series.and_then(|s| s.episode_number),
        }
    }
}

/// The library rows for `ids`, in one store call. An id with no row is
/// simply absent: the lists that use this still show it, unnamed. Any other
/// store error fails the request rather than dropping entries one by one.
async fn items_by_id(
    state: &AppState,
    ids: &[u64],
) -> Result<std::collections::HashMap<u64, pharos_core::MediaItem>, actix_web::Error> {
    let items = pharos_core::MediaStore::get_many(&state.stores, ids)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    Ok(items.into_iter().map(|i| (i.id, i)).collect())
}

async fn damaged_files(
    state: web::Data<AppState>,
    user: AuthUser,
) -> Result<impl Responder, actix_web::Error> {
    require_admin(&user)?;
    let Some(memo) = state.integrity_memo.as_ref() else {
        return Err(error::ErrorServiceUnavailable(
            "no integrity memo on this build/platform (needs unix + the ffmpeg-lib backend)",
        ));
    };
    // The memo is a HashMap; sort so the listing is stable between requests.
    let mut damaged = memo.damaged();
    damaged.sort_unstable_by_key(|(id, _)| *id);
    // A row that is gone (`NotFound`) is exactly the case this route exists
    // to still surface — see the doc comment above.
    let ids: Vec<u64> = damaged.iter().map(|(id, _)| *id).collect();
    let items = items_by_id(&state, &ids).await?;
    let mut out = Vec::with_capacity(damaged.len());
    for (id, entry) in damaged {
        let r = &entry.report;
        out.push(DamagedFileDto {
            media_id: id.to_string(),
            file: FileNaming::of(items.get(&id)),
            checked_at: entry.checked_at,
            recheck_pending: state
                .integrity_sweep
                .as_ref()
                .is_some_and(|s| s.is_queued(id)),
            verdict: r.label(),
            first_fault: r.first_fault.clone(),
            first_fault_ms: r.first_fault_ms,
            demux_errors: r.demux_errors,
            corrupt_packets: r.corrupt_packets,
            read_errors: r.read_errors,
            scanned_ms: r.scanned_ms,
            declared_ms: r.declared_ms,
            sound_gaps: r.sound.as_ref().map_or(0, |s| s.gaps),
            sound_clicks: r.sound.as_ref().map_or(0, |s| s.clicks),
            ranges: r
                .damage_ranges()
                .into_iter()
                .map(|d| DamageRangeDto {
                    start_ms: d.start_ms,
                    end_ms: d.end_ms,
                })
                .collect(),
        });
    }
    Ok(web::Json(out))
}

/// One listener's flag on a song's lyrics. `ItemId` is the song's id as a
/// string (as `MediaId` is in the integrity list), `UserId` the flagging
/// user's 32-hex id, `Reason` `wrong_song` or `out_of_time`, `FlaggedAt`
/// ISO 8601.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct LyricsFlagDto {
    item_id: String,
    name: String,
    user_id: String,
    user_name: String,
    reason: &'static str,
    flagged_at: String,
}

/// `GET /admin/lyricsflags` — every lyrics flag, newest first.
async fn lyrics_flags(
    state: web::Data<AppState>,
    user: AuthUser,
) -> Result<impl Responder, actix_web::Error> {
    require_admin(&user)?;
    let rows = state
        .stores
        .lyrics_flags()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    Ok(web::Json(
        rows.into_iter()
            .map(|r| LyricsFlagDto {
                item_id: r.item_id.to_string(),
                name: r.item_name,
                user_id: r.user_id.0.simple().to_string(),
                user_name: r.user_name,
                reason: r.reason.label(),
                flagged_at: iso8601_from_unix(r.flagged_at),
            })
            .collect::<Vec<_>>(),
    ))
}

/// `POST /admin/lyricsflags/{id}/clear` — dismiss every flag on one song.
/// 204 whether or not the song had any (a second click is not an error);
/// 400 for an id that is not a stored item's.
async fn clear_lyrics_flags(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> Result<HttpResponse, actix_web::Error> {
    require_admin(&user)?;
    let raw = path.into_inner();
    let item: u64 = raw
        .parse()
        .map_err(|_| error::ErrorBadRequest("invalid item id"))?;
    let removed = state.stores.clear_lyrics_flags(item).await.map_err(|e| {
        tracing::warn!(item, admin = %user.0.name, error = %e, "lyrics flags clear failed");
        error::ErrorInternalServerError(e.to_string())
    })?;
    tracing::info!(item, admin = %user.0.name, removed, "lyrics flags cleared");
    Ok(HttpResponse::NoContent().finish())
}

/// `GET /admin/integrity/status` — how far the sweep has got: files in
/// scope, files with a verdict, files damaged, re-checks waiting.
///
/// `Checked` counts any verdict for the id, whatever state the file was in
/// then: a `stat` per file to confirm each is current would be thousands of
/// NFS round trips per page view. A changed file therefore counts as checked
/// until the sweep reaches it again. Every count is over files the library
/// holds now, so `Damaged` can be lower than the damaged list, which also
/// keeps verdicts for files since removed.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct IntegrityStatusDto {
    eligible: usize,
    checked: usize,
    damaged: usize,
    queued: usize,
    /// Files in a format nothing here can verify (rar comics, DRM-locked
    /// Kindle files). Left out of `Eligible`, so "all checked" is reachable.
    not_checkable: usize,
}

async fn integrity_status(
    state: web::Data<AppState>,
    user: AuthUser,
) -> Result<impl Responder, actix_web::Error> {
    require_admin(&user)?;
    let (Some(memo), Some(sweep)) = (
        state.integrity_memo.as_ref(),
        state.integrity_sweep.as_ref(),
    ) else {
        return Err(error::ErrorServiceUnavailable(
            "no integrity sweep on this build/platform (needs unix + the ffmpeg-lib backend)",
        ));
    };
    // The shared cached list: this page must not cost a full store read.
    let items = state
        .list_items_cached()
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    let (mut eligible, mut checked, mut damaged, mut not_checkable) = (0, 0, 0, 0);
    for it in items
        .iter()
        .filter(|it| crate::integrity_sweep::scannable(it))
    {
        if sweep.has_not_checkable(it.id) {
            not_checkable += 1;
            continue;
        }
        eligible += 1;
        match memo.recorded_damaged(it.id) {
            Some(true) => {
                checked += 1;
                damaged += 1;
            }
            Some(false) => checked += 1,
            None => {}
        }
    }
    Ok(web::Json(IntegrityStatusDto {
        eligible,
        checked,
        damaged,
        queued: sweep.queued_len(),
        not_checkable,
    }))
}

/// `POST /admin/integrity/{id}/recheck` — read this one file again, now.
///
/// 202: queued, and the sweep is woken. The old verdict stays listed, with
/// `RecheckPending`, until the new one lands. 404 for an id the library does
/// not hold; 400 for one the sweep cannot read (a remote origin); 503 on a
/// replica that is not the background leader.
async fn integrity_recheck(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> Result<HttpResponse, actix_web::Error> {
    require_admin(&user)?;
    let raw = path.into_inner();
    let answer = integrity_recheck_inner(&state, &raw).await;
    log_refusal("integrity re-check", &raw, &answer);
    answer
}

async fn integrity_recheck_inner(
    state: &AppState,
    raw: &str,
) -> Result<HttpResponse, actix_web::Error> {
    let Some(sweep) = state.integrity_sweep.as_ref() else {
        return Err(error::ErrorServiceUnavailable(
            "no integrity sweep on this build/platform (needs unix + the ffmpeg-lib backend)",
        ));
    };
    // The queue is this process's, and only the background leader sweeps
    // (T85). Accepting the request on a follower would queue it forever.
    if !state.is_bg_leader() {
        return Err(error::ErrorServiceUnavailable(
            "this replica does not run the integrity sweep; try again",
        ));
    }
    let id: u64 = raw
        .parse()
        .map_err(|_| error::ErrorBadRequest(format!("not a media id: {raw:?}")))?;
    let item = match pharos_core::MediaStore::get(&state.stores, id).await {
        Ok(item) => item,
        Err(pharos_core::DomainError::NotFound(_)) => {
            return Err(error::ErrorNotFound(format!("no media item {id}")))
        }
        Err(e) => return Err(error::ErrorInternalServerError(e.to_string())),
    };
    if !crate::integrity_sweep::scannable(&item) {
        return Err(error::ErrorBadRequest(format!(
            "media item {id} is not a local file and cannot be checked"
        )));
    }
    let newly = sweep.request(id);
    tracing::info!(
        item = id,
        path = %item.path.display(),
        already_queued = !newly,
        "integrity re-check requested",
    );
    Ok(HttpResponse::Accepted().finish())
}

/// `GET /admin/integrity/deep` — every deep check this process has run or is
/// running, newest first, named as a person would name the file.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct DeepCheckDto {
    media_id: String,
    #[serde(flatten)]
    file: FileNaming,
    state: &'static str,
    errors: u64,
    first_error: Option<String>,
    first_error_ms: Option<u64>,
    requested_at: i64,
    finished_at: Option<i64>,
    elapsed_secs: Option<u64>,
    detail: Option<String>,
}

async fn deep_checks(
    state: web::Data<AppState>,
    user: AuthUser,
) -> Result<impl Responder, actix_web::Error> {
    require_admin(&user)?;
    let Some(deep) = state.integrity_deep.as_ref() else {
        return Err(error::ErrorServiceUnavailable(
            "deep checks are not set up on this server",
        ));
    };
    if !state.is_bg_leader() {
        tracing::info!("deep check list refused: this replica is not the background leader");
        return Err(error::ErrorServiceUnavailable(
            "this replica does not run deep checks; try again",
        ));
    }
    let entries = deep.list();
    let ids: Vec<u64> = entries.iter().map(|e| e.id).collect();
    let items = items_by_id(&state, &ids).await?;
    let mut out = Vec::with_capacity(entries.len());
    for e in entries {
        out.push(DeepCheckDto {
            media_id: e.id.to_string(),
            file: FileNaming::of(items.get(&e.id)),
            state: e.state.label(),
            errors: e.report.errors,
            first_error: e.report.first_error,
            first_error_ms: e.report.first_error_ms,
            requested_at: e.requested_at,
            finished_at: e.finished_at,
            elapsed_secs: e.elapsed_secs,
            detail: e.detail,
        });
    }
    Ok(web::Json(out))
}

/// `POST /admin/integrity/{id}/deep` — decode this one file fully.
///
/// 202: queued (or already queued). 404 unknown id; 400 for a book (no frames
/// to decode; the regular check already reads every part of it) or a remote
/// origin; 503 where deep checks are not set up, or on a replica that is not
/// the background leader, whose results the page would never see.
async fn deep_check_request(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> Result<HttpResponse, actix_web::Error> {
    require_admin(&user)?;
    let raw = path.into_inner();
    let answer = deep_check_request_inner(&state, &raw).await;
    log_refusal("deep check", &raw, &answer);
    answer
}

/// The refusal side of an admin integrity request states as much as the
/// acceptance does: which id, which answer, and why (ODD symmetry).
fn log_refusal(what: &str, raw_id: &str, answer: &Result<HttpResponse, actix_web::Error>) {
    if let Err(e) = answer {
        tracing::info!(
            media_id = raw_id,
            status = e.as_response_error().status_code().as_u16(),
            reason = %e,
            "{what} refused",
        );
    }
}

async fn deep_check_request_inner(
    state: &AppState,
    raw: &str,
) -> Result<HttpResponse, actix_web::Error> {
    let Some(deep) = state.integrity_deep.as_ref() else {
        return Err(error::ErrorServiceUnavailable(
            "deep checks are not set up on this server",
        ));
    };
    if !state.is_bg_leader() {
        return Err(error::ErrorServiceUnavailable(
            "this replica does not run deep checks; try again",
        ));
    }
    let id: u64 = raw
        .parse()
        .map_err(|_| error::ErrorBadRequest(format!("not a media id: {raw:?}")))?;
    let item = match pharos_core::MediaStore::get(&state.stores, id).await {
        Ok(item) => item,
        Err(pharos_core::DomainError::NotFound(_)) => {
            return Err(error::ErrorNotFound(format!("no media item {id}")))
        }
        Err(e) => return Err(error::ErrorInternalServerError(e.to_string())),
    };
    if item.kind == pharos_core::MediaKind::Book {
        return Err(error::ErrorBadRequest(
            "books have no frames to decode; the regular check reads every part of a book",
        ));
    }
    if !crate::integrity_sweep::scannable(&item) {
        return Err(error::ErrorBadRequest(format!(
            "media item {id} is not a local file and cannot be checked"
        )));
    }
    use crate::integrity_deep::{Requested, MAX_WAITING};
    let requested = deep.request(&item);
    match requested {
        Requested::QueueFull => {
            return Err(error::ErrorTooManyRequests(format!(
                "too many deep checks are waiting ({MAX_WAITING}); try again when some finish"
            )))
        }
        Requested::Unavailable => {
            return Err(error::ErrorInternalServerError(
                "the deep check queue is unavailable after an internal fault; restart the server",
            ))
        }
        Requested::Queued | Requested::AlreadyInProgress => {}
    }
    tracing::info!(
        item = id,
        path = %item.path.display(),
        already_in_progress = requested == Requested::AlreadyInProgress,
        "deep check requested",
    );
    Ok(HttpResponse::Accepted().finish())
}

/// `POST /Library/Refresh` — Jellyfin's "Scan All Libraries" (the dashboard
/// button and the `refreshLibrary` flows). Spawns a background scan of every
/// configured media root and returns `204` immediately; the `LibraryChanged`
/// broadcast on completion lets connected clients invalidate caches. (Jellyfin's
/// UI polls `/ScheduledTasks` for progress — not implemented; the broadcast
/// suffices.)
///
/// pharos extension: `?force=true` re-probes every file, bypassing the
/// incremental `(mtime, size)` skip. The recovery path for a probe-schema
/// change (e.g. embedded-font `MediaAttachments`) whose new fields the
/// incremental scan would never backfill onto byte-identical existing files.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case", default)]
struct LibraryRefreshQuery {
    force: bool,
}

async fn library_refresh(
    state: web::Data<AppState>,
    user: AuthUser,
    q: CiQuery<LibraryRefreshQuery>,
) -> Result<impl Responder, actix_web::Error> {
    require_admin(&user)?;
    let state = state.into_inner();
    let roots = state.media_roots.clone();
    tracing::info!(
        force = q.force,
        roots = roots.len(),
        "library refresh requested"
    );
    // Shares the scan spawn with the add-library wizard: cfg-gated prober
    // (the distroless OCI image ships no `ffprobe`, so the libav prober is
    // mandatory there) + the post-scan library-id backfill + delta broadcast.
    crate::api::jellyfin::items::spawn_scan(state, roots, q.force);
    Ok(HttpResponse::NoContent().finish())
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct SystemConfigurationBody {
    server_name: Option<String>,
    login_disclaimer: Option<String>,
    custom_css: Option<String>,
}

async fn post_system_configuration(
    state: web::Data<AppState>,
    user: AuthUser,
    body: web::Bytes,
) -> Result<impl Responder, actix_web::Error> {
    require_admin(&user)?;
    // jellyfin-web's dashboard form POSTs a giant JSON blob — we only
    // mutate the three branding-style fields. Everything else is
    // accepted-and-ignored (pharos's other runtime config still lives
    // in config.toml, re-read on restart).
    let parsed: SystemConfigurationBody = if body.is_empty() {
        SystemConfigurationBody::default()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    let cfg = pharos_store_sqlx::RuntimeConfig {
        server_name: parsed
            .server_name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        login_disclaimer: parsed.login_disclaimer,
        custom_css: parsed.custom_css,
    };
    state
        .stores
        .set_runtime_config(&cfg)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    Ok(HttpResponse::NoContent().finish())
}

/// T72 — persist a named configuration section (`encoding`, `network`,
/// `metadata`, `livetv`, …). jellyfin-web's dashboard POSTs the section's
/// full form blob here; pharos stores it as an opaque JSON object keyed by
/// the section name and overlays it on the served defaults on the matching
/// GET, so the change survives restart. The incoming object is merged into
/// any previously-stored blob (a partial patch keeps prior keys), then
/// persisted. Non-object bodies are rejected — every Jellyfin section form
/// is a JSON object.
async fn post_system_configuration_key(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
    body: web::Bytes,
) -> Result<impl Responder, actix_web::Error> {
    require_admin(&user)?;
    let key = path.into_inner().to_ascii_lowercase();
    let incoming: serde_json::Value = if body.is_empty() {
        serde_json::json!({})
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| error::ErrorBadRequest(format!("invalid configuration JSON: {e}")))?
    };
    let patch = incoming
        .as_object()
        .ok_or_else(|| error::ErrorBadRequest("configuration body must be a JSON object"))?;
    // Merge onto any prior stored blob so a partial POST keeps earlier keys.
    let mut merged = match state
        .stores
        .load_named_config(&key)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?
    {
        Some(raw) => serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&raw)
            .unwrap_or_default(),
        None => serde_json::Map::new(),
    };
    for (k, v) in patch {
        merged.insert(k.clone(), v.clone());
    }
    let serialized = serde_json::Value::Object(merged).to_string();
    state
        .stores
        .set_named_config(&key, &serialized)
        .await
        .map_err(|e| error::ErrorInternalServerError(e.to_string()))?;
    Ok(HttpResponse::NoContent().finish())
}

/// `Ok` for an admin. A refusal answers 403, logs a WARN naming the user and
/// counts under `pharos_admin_required_total`.
pub(super) fn require_admin(user: &AuthUser) -> Result<(), actix_web::Error> {
    if !user.0.policy.admin {
        metrics::counter!("pharos_admin_required_total").increment(1);
        tracing::warn!(user = %user.0.name, "refused an admin-only request");
        return Err(error::ErrorForbidden("admin required"));
    }
    Ok(())
}

fn parse_user_id(s: &str) -> Result<UserId, actix_web::Error> {
    Uuid::parse_str(s)
        .map(UserId)
        .map_err(|_| error::ErrorBadRequest("invalid user id"))
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct LogFileDto {
    name: String,
    size: u64,
    date_modified: String,
}

/// `/System/Logs` — list regular files in `[obs].log_dir`. Returns
/// `[]` when log_dir is unset. Admin-only.
async fn system_logs(
    state: web::Data<AppState>,
    user: AuthUser,
) -> Result<impl Responder, actix_web::Error> {
    require_admin(&user)?;
    let Some(dir) = state.log_dir.as_ref() else {
        return Ok(crate::api::jellyfin::wire::json(&Vec::<LogFileDto>::new()));
    };
    let entries = match std::fs::read_dir(dir) {
        Ok(it) => it,
        Err(_) => return Ok(crate::api::jellyfin::wire::json(&Vec::<LogFileDto>::new())),
    };
    let mut out: Vec<LogFileDto> = Vec::new();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let size = meta.len();
        let mtime_secs = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let mtime_iso = crate::api::jellyfin::dto::format_iso8601(mtime_secs);
        out.push(LogFileDto {
            name,
            size,
            date_modified: mtime_iso,
        });
    }
    out.sort_by(|a, b| b.date_modified.cmp(&a.date_modified));
    Ok(crate::api::jellyfin::wire::json(&out))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
struct LogFileQuery {
    name: String,
}

/// `/System/Logs/Log?name=…` — stream a single log file's body.
/// Path traversal blocked: the resolved file's parent must equal
/// `state.log_dir` exactly.
async fn system_logs_file(
    state: web::Data<AppState>,
    user: AuthUser,
    q: CiQuery<LogFileQuery>,
) -> Result<impl Responder, actix_web::Error> {
    require_admin(&user)?;
    let Some(dir) = state.log_dir.as_ref() else {
        return Err(error::ErrorNotFound("no log dir configured"));
    };
    let candidate = dir.join(&q.name);
    let canon_parent = candidate
        .parent()
        .and_then(|p| p.canonicalize().ok())
        .ok_or_else(|| error::ErrorBadRequest("invalid log path"))?;
    let canon_dir = dir
        .canonicalize()
        .map_err(|_| error::ErrorInternalServerError("log_dir missing"))?;
    if canon_parent != canon_dir {
        return Err(error::ErrorBadRequest("log path escapes log_dir"));
    }
    let body = std::fs::read(&candidate).map_err(|_| error::ErrorNotFound("log file not found"))?;
    Ok(HttpResponse::Ok()
        .content_type("text/plain; charset=utf-8")
        .body(body))
}
