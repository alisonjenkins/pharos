//! Auth domain: types + IO traits. No password hashing here — that lives
//! in the `pharos-server` adapter `BuiltinAuth`. Argon2 has no business in
//! the domain layer; the trait stores opaque password hashes already
//! prepared by the auth backend.

use crate::SecretString;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct UserId(pub Uuid);

impl UserId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for UserId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for UserId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

/// A user's full permission set (T68). Mirrors the load-bearing fields of
/// Jellyfin's C# `UserPolicy`. Persisted as a JSON blob (`users.policy_json`)
/// alongside the fast-path `admin` column; the DTO layer maps it to the wire
/// `UserPolicyDto`.
///
/// Not `Copy` (carries `Vec`s / `String`), and not `Eq` (`AccessSchedule`
/// hours are `f64`). [`Default`] is hand-written to be fully permissive so a
/// freshly-created user is unrestricted — matching the values pharos hardcoded
/// before the field set grew (so default users' wire output is unchanged).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UserPolicy {
    pub admin: bool,
    /// A disabled user cannot authenticate (enforced in the auth backend).
    pub is_disabled: bool,
    /// Hidden users are omitted from the login user-picker.
    pub is_hidden: bool,
    /// When `true` the user sees every library; when `false` only the
    /// libraries whose wire id is in [`Self::enabled_folders`].
    pub enable_all_folders: bool,
    /// Library wire ids the user may browse when `!enable_all_folders`.
    pub enabled_folders: Vec<String>,
    /// Max allowed parental-rating score (see the config rating table). `None`
    /// = unrestricted. An item whose rating scores above this is filtered.
    pub max_parental_rating: Option<i32>,
    /// Item types whose unrated members are blocked (e.g. `["Movie"]`).
    pub block_unrated_items: Vec<String>,
    /// Items carrying any of these tags are hidden from the user.
    pub blocked_tags: Vec<String>,
    /// When non-empty, only items carrying one of these tags are shown.
    pub allowed_tags: Vec<String>,
    /// Time windows during which the user may access the server.
    pub access_schedules: Vec<AccessSchedule>,
    /// `0` = unlimited concurrent sessions.
    pub max_active_sessions: i32,
    /// `-1` = unlimited failed attempts before lockout.
    pub login_attempts_before_lockout: i32,
    /// `0` = no remote bitrate cap.
    pub remote_client_bitrate_limit: i32,
    pub enable_live_tv_access: bool,
    pub enable_content_downloading: bool,
    /// Jellyfin `SyncPlayUserAccessType`: `CreateAndJoinGroups` | `JoinGroups`
    /// | `None`.
    pub sync_play_access: String,
}

/// Jellyfin's lockout limit when a policy says `0`.
const DEFAULT_LOGIN_ATTEMPTS_BEFORE_LOCKOUT: i32 = 3;

impl UserPolicy {
    /// An administrator who can sign in: the accounts that keep the
    /// dashboard reachable (V1603).
    pub fn is_enabled_admin(&self) -> bool {
        self.admin && !self.is_disabled
    }

    /// Whether this user may see the library with `wire_id`
    /// (`EnableAllFolders` / `EnabledFolders`).
    pub fn allows_library(&self, wire_id: &str) -> bool {
        self.enable_all_folders || self.enabled_folders.iter().any(|f| f == wire_id)
    }

    /// Whether the user may use the server on `weekday` (0 = Sunday) at
    /// `hour` (fractional, 0.0 to 24.0), both in server local time. No
    /// schedules means always (Jellyfin `IsParentalScheduleAllowed`, V578).
    pub fn within_access_schedule(&self, weekday: u8, hour: f64) -> bool {
        self.access_schedules.is_empty()
            || self
                .access_schedules
                .iter()
                .any(|s| s.allows(weekday, hour))
    }

    /// Consecutive failed password logins that disable the user, or `None`
    /// for no lockout. Jellyfin `UserManager.UpdatePolicyAsync`: `-1` is
    /// unlimited and `0` means its default of 3 (T68, V577).
    pub fn lockout_threshold(&self) -> Option<i32> {
        match self.login_attempts_before_lockout {
            n if n < 0 => None,
            0 => Some(DEFAULT_LOGIN_ATTEMPTS_BEFORE_LOCKOUT),
            n => Some(n),
        }
    }
}

impl Default for UserPolicy {
    fn default() -> Self {
        Self {
            admin: false,
            is_disabled: false,
            is_hidden: false,
            enable_all_folders: true,
            enabled_folders: Vec::new(),
            max_parental_rating: None,
            block_unrated_items: Vec::new(),
            blocked_tags: Vec::new(),
            allowed_tags: Vec::new(),
            access_schedules: Vec::new(),
            max_active_sessions: 0,
            login_attempts_before_lockout: -1,
            remote_client_bitrate_limit: 0,
            enable_live_tv_access: true,
            enable_content_downloading: true,
            sync_play_access: "CreateAndJoinGroups".to_string(),
        }
    }
}

/// A recurring weekly access window (Jellyfin `AccessSchedule`). Hours are
/// fractional (`8.5` = 08:30) to match jellyfin-web's serialization.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AccessSchedule {
    pub day_of_week: String,
    pub start_hour: f64,
    pub end_hour: f64,
}

impl AccessSchedule {
    /// Jellyfin `UserEntityExtensions.IsParentalScheduleAllowed`: the day
    /// matches and `start_hour <= hour <= end_hour`, both ends inclusive.
    /// `weekday` is 0 = Sunday. `Everyday`, `Weekday` (Mon-Fri) and
    /// `Weekend` (Sat, Sun) are Jellyfin's `DynamicDayOfWeek` groups; an
    /// unrecognised day matches nothing, so a typo restricts rather than
    /// opens access.
    pub fn allows(&self, weekday: u8, hour: f64) -> bool {
        let day_matches = match self.day_of_week.as_str() {
            "Sunday" => weekday == 0,
            "Monday" => weekday == 1,
            "Tuesday" => weekday == 2,
            "Wednesday" => weekday == 3,
            "Thursday" => weekday == 4,
            "Friday" => weekday == 5,
            "Saturday" => weekday == 6,
            "Everyday" => true,
            "Weekday" => (1..=5).contains(&weekday),
            "Weekend" => weekday == 0 || weekday == 6,
            _ => false,
        };
        day_matches && hour >= self.start_hour && hour <= self.end_hour
    }
}

impl Default for AccessSchedule {
    fn default() -> Self {
        Self {
            day_of_week: "Everyday".to_string(),
            start_hour: 0.0,
            end_hour: 24.0,
        }
    }
}

/// Public user projection — no password hash. Safe to send to clients
/// (after additional auth checks at the API layer).
#[derive(Debug, Clone, PartialEq)]
pub struct User {
    pub id: UserId,
    pub name: String,
    pub policy: UserPolicy,
    /// Derived at projection time so the public surface knows whether
    /// a hash was set without having to expose the hash itself.
    pub has_password: bool,
}

/// Internal record carrying the password hash. Only `UserStore` callers
/// (auth backend) see this.
#[derive(Debug, Clone)]
pub struct UserRecord {
    pub id: UserId,
    pub name: String,
    pub password_hash: SecretString,
    pub policy: UserPolicy,
}

impl UserRecord {
    pub fn into_user(self) -> User {
        let has_password = !self.password_hash.expose().is_empty();
        User {
            id: self.id,
            name: self.name,
            policy: self.policy,
            has_password,
        }
    }
}

/// Auth tokens are opaque high-entropy strings. Wrap in `SecretString`
/// so accidental logs render `<redacted>` (V8).
#[derive(Debug, Clone)]
pub struct AuthToken(pub SecretString);

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("invalid credentials")]
    InvalidCredentials,
    #[error("invalid token")]
    InvalidToken,
    #[error("user not found")]
    UserNotFound,
    #[error("user name already taken")]
    Conflict,
    #[error("backend: {0}")]
    Backend(String),
}

pub type AuthResult<T> = Result<T, AuthError>;

/// What a guarded user write sees of the other accounts, counted inside the
/// store's admin-wide lock, so two writes racing to remove the last admins
/// see each other's result (V1603).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdminCensus {
    /// Enabled administrators other than the account being written.
    pub other_enabled_admins: usize,
}

/// What a policy write does to the account's consecutive-failed-login
/// count (V577). An admin enabling an account starts it from a clean count,
/// written in the same transaction as the policy so the two cannot part: a
/// re-enable that committed with the old count would let the next typo lock
/// the account again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailedLogins {
    /// Leave the count as stored.
    Keep,
    /// Zero it with the policy write.
    Reset,
}

/// Persistence of users (incl. password hashes).
pub trait UserStore: Send + Sync {
    fn create(
        &self,
        record: UserRecord,
    ) -> impl std::future::Future<Output = AuthResult<()>> + Send;

    fn lookup_by_name(
        &self,
        name: &str,
    ) -> impl std::future::Future<Output = AuthResult<UserRecord>> + Send;

    /// Every user whose name equals `name` ignoring case, exact match first
    /// then by name. The login lookup (Jellyfin matches names without regard
    /// to case); an empty vec means no such user. Case folding is the
    /// backend's: ASCII-only on sqlite, locale-aware `LOWER` on postgres.
    fn lookup_by_name_ignore_case(
        &self,
        name: &str,
    ) -> impl std::future::Future<Output = AuthResult<Vec<UserRecord>>> + Send;

    fn get(&self, id: UserId) -> impl std::future::Future<Output = AuthResult<UserRecord>> + Send;

    /// List every user. Ordered by name for stable admin-UI rendering.
    /// T46 — admin endpoints need this for `/Users` (admin variant).
    fn list(&self) -> impl std::future::Future<Output = AuthResult<Vec<UserRecord>>> + Send;

    /// Drop a user + cascade their tokens + user_data rows. T46.
    fn delete(&self, id: UserId) -> impl std::future::Future<Output = AuthResult<()>> + Send;

    /// Overwrite the user's `UserPolicy`. T46 — admin endpoint
    /// `POST /Users/{id}/Policy`.
    fn set_policy(
        &self,
        id: UserId,
        policy: UserPolicy,
    ) -> impl std::future::Future<Output = AuthResult<()>> + Send;

    /// Read-modify-write the user's policy as one atomic step: the store
    /// locks the user's row (postgres `SELECT … FOR UPDATE`, sqlite
    /// `BEGIN IMMEDIATE`), hands the current policy to `patch`, writes what
    /// it returns and commits, so no other write to the row — another
    /// replica's patch, or the lockout's [`Self::disable_user`] — can land
    /// between the read and the write and be overwritten (V1603). `patch`
    /// changes only the fields it means to; an `Err` from it rolls back and
    /// is returned as is. Returns the stored policy.
    ///
    /// `patch` also gets the [`AdminCensus`], counted inside an admin-wide
    /// lock that every `update_policy` and [`Self::delete_checked`] takes
    /// (postgres `pg_advisory_xact_lock`, sqlite's database write lock), so
    /// a last-admin check made in `patch` cannot pass on a count another
    /// in-flight write is about to change.
    ///
    /// With [`FailedLogins::Reset`] the failed-login count is zeroed by the
    /// same write, so the policy and the clean count commit together or not
    /// at all (an `Err` from `patch` leaves both as they were) (V577).
    fn update_policy<F, E>(
        &self,
        id: UserId,
        logins: FailedLogins,
        patch: F,
    ) -> impl std::future::Future<Output = Result<UserPolicy, E>> + Send
    where
        F: FnOnce(UserPolicy, AdminCensus) -> Result<UserPolicy, E> + Send,
        E: From<AuthError> + Send;

    /// [`Self::delete`] under the same admin-wide lock as
    /// [`Self::update_policy`]: `check` sees the user's stored policy and the
    /// [`AdminCensus`], and an `Err` from it deletes nothing and is returned
    /// as is (V1603).
    fn delete_checked<F, E>(
        &self,
        id: UserId,
        check: F,
    ) -> impl std::future::Future<Output = Result<(), E>> + Send
    where
        F: FnOnce(&UserPolicy, AdminCensus) -> Result<(), E> + Send,
        E: From<AuthError> + Send;

    /// Atomically replace a user's password hash (single UPDATE). The
    /// password-change endpoint MUST use this rather than delete+create —
    /// a failed re-create after a delete would irreversibly destroy the
    /// account and all cascaded data.
    fn set_password(
        &self,
        id: UserId,
        password_hash: SecretString,
    ) -> impl std::future::Future<Output = AuthResult<()>> + Send;

    /// Atomically add one to the user's consecutive-failed-login counter and
    /// return the new value (T68, V577).
    fn record_failed_login(
        &self,
        id: UserId,
    ) -> impl std::future::Future<Output = AuthResult<i32>> + Send;

    /// Zero the consecutive-failed-login counter (successful login, or an
    /// admin re-enabling a locked-out user).
    fn reset_failed_logins(
        &self,
        id: UserId,
    ) -> impl std::future::Future<Output = AuthResult<()>> + Send;

    /// Set only `is_disabled` on the user's policy, leaving every other
    /// field as stored. The lockout uses this instead of `set_policy`, whose
    /// read-modify-write could overwrite a concurrent admin edit (V577).
    /// It takes the same admin-wide lock as [`Self::update_policy`] (postgres
    /// advisory lock in its own transaction; sqlite's write lock): it lands
    /// wholly before or after a patch or a guarded delete, never between
    /// their census read and commit (V1603). It disables any account, the
    /// last enabled administrator included (V577); `pharos admin
    /// enable-user` recovers that from the host. Idempotent.
    fn disable_user(&self, id: UserId) -> impl std::future::Future<Output = AuthResult<()>> + Send;
}

/// An API key is stored as an ordinary token whose `device_id` is this prefix
/// plus the app name. Session-level revocation must not touch these.
pub const API_KEY_DEVICE_PREFIX: &str = "apikey:";
/// Stable handle for a stored token, safe to log and keep: it is the
/// at-rest SHA-256 hash, which cannot be turned back into the secret.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TokenId(pub String);

/// A freshly issued token: the secret (shown once) and its [`TokenId`].
#[derive(Debug, Clone)]
pub struct IssuedToken {
    pub id: TokenId,
    pub secret: AuthToken,
    /// When the token stops working, unix seconds: the requested lifetime,
    /// cut short to the parent's expiry for a child token.
    pub expires_at: i64,
}

/// What a stored token may do. A closed set: a new scope is a deliberate
/// code change, and every consumer matches it exhaustively.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TokenScope {
    /// The owner's full permissions. Every token issued before scopes existed,
    /// and every token a login issues.
    #[default]
    Full,
    /// Playback endpoints only: what a cast receiver needs to fetch and
    /// report on the media it was told to play.
    Playback,
    /// Media and image GET/HEAD endpoints only: what a native client without
    /// cookie support needs to load posters and media streams via `?api_key=`.
    Media,
    /// A redeemed guest pass (ADR-0173): its group's join, state and leave,
    /// and playback of what that group has queued, nothing else. The token's
    /// user is the pass's minter, whose access every visibility check uses.
    Guest {
        pass: crate::guest_pass::GuestPassId,
    },
}

/// The `scope` column's prefix for a [`TokenScope::Guest`] token; the pass
/// id follows it.
pub const GUEST_SCOPE_PREFIX: &str = "guest:";

impl TokenScope {
    /// Stable string for logs and metrics labels.
    pub fn label(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Playback => "playback",
            Self::Media => "media",
            Self::Guest { .. } => "guest",
        }
    }

    /// The value stored in the `scope` column. `Full` is stored as absent, so
    /// a row written by [`TokenStore::issue`] is the same row it always was.
    /// A guest token stores its pass: `guest:<pass id>`.
    pub fn to_stored(self) -> Option<String> {
        match self {
            Self::Full => None,
            Self::Playback | Self::Media => Some(self.label().to_owned()),
            Self::Guest { pass } => Some(format!("{GUEST_SCOPE_PREFIX}{pass}")),
        }
    }

    /// Parse the `scope` column. `NULL` (every pre-scope row) is `Full`; a
    /// value this build does not know is an error, never a silent `Full`.
    pub fn from_stored(stored: Option<&str>) -> AuthResult<Self> {
        match stored {
            None | Some("full") => Ok(Self::Full),
            Some("playback") => Ok(Self::Playback),
            Some("media") => Ok(Self::Media),
            Some(other) => other
                .strip_prefix(GUEST_SCOPE_PREFIX)
                .and_then(crate::guest_pass::GuestPassId::parse)
                .map(|pass| Self::Guest { pass })
                .ok_or_else(|| {
                    AuthError::Backend(format!(
                        "unknown token scope {other:?} in auth_tokens.scope"
                    ))
                }),
        }
    }

    /// The pass a guest token was issued for; `None` for every other scope.
    pub fn guest_pass(self) -> Option<crate::guest_pass::GuestPassId> {
        match self {
            Self::Guest { pass } => Some(pass),
            _ => None,
        }
    }
}

/// The user and scope a presented token resolves to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedToken {
    pub user: UserId,
    pub scope: TokenScope,
}

/// Which of a user's tokens a revoke is about to remove; the argument of
/// [`TokenStore::count_live_children`], mirroring the revoke methods.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenSelector<'a> {
    /// The one token with this secret ([`TokenStore::revoke`]).
    Token(&'a str),
    /// Every token of this device ([`TokenStore::revoke_tokens_by_device`]).
    Device(&'a str),
    /// Every session token but this one ([`TokenStore::revoke_sessions_except`]).
    AllExcept(Option<Keep<'a>>),
}

/// What a bulk revoke ([`TokenStore::revoke_sessions_except`]) keeps, named
/// by a presented token, and what it does when that token is gone by the
/// time it runs. Resolved inside the delete itself, so a concurrent
/// removal cannot change what it spares halfway.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keep<'a> {
    /// The presented token alone, with the parents it hangs from (which a
    /// cascade would otherwise take with them); the session's other
    /// children (its media and manage tokens) go. A password change: only
    /// the request's own credential stands after it. Gone: nothing is
    /// spared.
    Token(&'a str),
    /// The presented token's whole session, every child of it included. A
    /// sign-out of the other devices, which leaves this device as it was.
    /// Gone: nothing is revoked (the session asking is signed out by then).
    Session(&'a str),
}
impl<'a> Keep<'a> {
    /// The token naming the kept session.
    #[must_use]
    pub fn token(self) -> &'a str {
        match self {
            Self::Token(t) | Self::Session(t) => t,
        }
    }

    /// Whether a revoke whose kept session is gone removes nothing.
    #[must_use]
    pub fn revokes_nothing_if_gone(self) -> bool {
        matches!(self, Self::Session(_))
    }
}

/// Persistence of session tokens.
pub trait TokenStore: Send + Sync {
    /// Like [`TokenStore::issue`] but with a caller-chosen lifetime in
    /// seconds and scope, and the token's id returned beside the secret.
    fn issue_with_ttl(
        &self,
        user_id: UserId,
        device_id: &str,
        ttl_secs: i64,
        scope: TokenScope,
    ) -> impl std::future::Future<Output = AuthResult<IssuedToken>> + Send;

    /// Like [`TokenStore::issue_with_ttl`], for a token issued on the strength
    /// of `parent`: revoking `parent` by any path, or deleting its user,
    /// removes this token too, in the same statement (B543, V438). It never
    /// outlives `parent`: its expiry is the earlier of the two. Fails with
    /// [`AuthError::InvalidToken`] when `parent` is missing or expired.
    fn issue_child_with_ttl(
        &self,
        user_id: UserId,
        device_id: &str,
        ttl_secs: i64,
        scope: TokenScope,
        parent: &TokenId,
    ) -> impl std::future::Future<Output = AuthResult<IssuedToken>> + Send;

    /// How many live child tokens the tokens named by `selector` (all of
    /// `user`'s) have: what a revoke of that selection is about to take with
    /// it. Read-only and only for the revoke metric and log; the removal
    /// itself is the database cascade, which does not depend on this count.
    fn count_live_children(
        &self,
        user: UserId,
        selector: TokenSelector<'_>,
    ) -> impl std::future::Future<Output = AuthResult<u64>> + Send;

    /// Revoke by [`TokenId`]. Idempotent: an unknown id is `Ok`.
    fn revoke_by_id(
        &self,
        id: &TokenId,
    ) -> impl std::future::Future<Output = AuthResult<()>> + Send;

    fn issue(
        &self,
        user_id: UserId,
        device_id: &str,
    ) -> impl std::future::Future<Output = AuthResult<AuthToken>> + Send;

    /// The user and scope behind `token`.
    fn resolve_scoped(
        &self,
        token: &str,
    ) -> impl std::future::Future<Output = AuthResult<ResolvedToken>> + Send;

    /// The user behind `token`, ignoring its scope. Use [`Self::resolve_scoped`]
    /// wherever the scope decides whether a request may proceed.
    fn resolve(&self, token: &str) -> impl std::future::Future<Output = AuthResult<UserId>> + Send {
        async move { self.resolve_scoped(token).await.map(|r| r.user) }
    }

    fn revoke(&self, token: &str) -> impl std::future::Future<Output = AuthResult<()>> + Send;

    /// A stable id for `token` that is not the token: what a record that
    /// must end with the token stores in its place, so the secret is never
    /// written twice.
    fn token_id(&self, token: &str) -> String;

    /// The user whose live token has [`token_id`](Self::token_id) `id`.
    /// Fails like [`resolve`](Self::resolve) once that token is revoked or
    /// expired.
    fn resolve_token_id(
        &self,
        id: &str,
    ) -> impl std::future::Future<Output = AuthResult<UserId>> + Send;

    /// [`resolve_token_id`](Self::resolve_token_id), with the scope the
    /// token was issued with: what a record holding only the id (a play
    /// session's holder) needs to apply that scope's limits.
    fn resolve_scoped_token_id(
        &self,
        id: &str,
    ) -> impl std::future::Future<Output = AuthResult<ResolvedToken>> + Send;

    /// The `device_id` a live token was issued to, or `None` for an unknown or
    /// expired token. Lets a request that cannot carry a device id itself (a
    /// browser WebSocket handshake) still be attributed to its device.
    fn device_for_token(
        &self,
        token: &str,
    ) -> impl std::future::Future<Output = AuthResult<Option<String>>> + Send;

    /// The device of the session a live `token` belongs to: its parentless
    /// ancestor's for a child, however nested (a media or manage token carries a reserved id of its
    /// own), else its own. `None` for an unknown or expired token.
    fn session_device_for_token(
        &self,
        token: &str,
    ) -> impl std::future::Future<Output = AuthResult<Option<String>>> + Send;

    /// Tokens issued to `user`. Drives admin "active devices" list. Each
    /// entry carries the device_id (Emby-Authorization header) + issued_at
    /// unix-seconds. Token strings deliberately not exposed.
    fn tokens_for(
        &self,
        user: UserId,
    ) -> impl std::future::Future<Output = AuthResult<Vec<TokenRecord>>> + Send;

    /// Revoke every session (parentless token) belonging to `user` whose
    /// `device_id` matches the supplied value; their children go with them
    /// by the `parent_hash` cascade. A child's own device id is a reserved
    /// label, not a device, so a session that happens to carry that id
    /// never takes another session's children. Returns what the delete itself removed (rows,
    /// so the caller can 404 on a stale id, and the live sessions among
    /// them, for the audit).
    fn revoke_tokens_by_device(
        &self,
        user: UserId,
        device_id: &str,
    ) -> impl std::future::Future<Output = AuthResult<Revoked>> + Send;

    /// [`TokenStore::revoke_tokens_by_device`] on behalf of the session
    /// `caller` (any token of it) belongs to, checked in the same
    /// statement: nothing goes unless that session is still live, is
    /// `user`'s, and runs on another device than `device_id`. A user's own
    /// "sign out this device" (051 FR-802), which neither a revocation of
    /// the caller nor a sign-in landing meanwhile can turn on the caller's
    /// own device.
    fn revoke_device_for(
        &self,
        user: UserId,
        device_id: &str,
        caller: &str,
    ) -> impl std::future::Future<Output = AuthResult<Revoked>> + Send;

    /// Revoke every session token `user` holds except `keep` (all of them
    /// when `keep` is `None`). API keys (`device_id` starting with
    /// [`API_KEY_DEVICE_PREFIX`]) are not sessions and are never touched.
    /// `keep` is resolved in the same statement: a child keeps the parents
    /// it hangs from, and [`Keep::Session`] also the session's other child
    /// tokens (its media and manage tokens), which [`Keep::Token`] revokes.
    /// Returns what the delete itself
    /// removed; its `sessions` leave out the kept session's device, which
    /// stays signed in even when an older token of it goes. A `keep` that
    /// is not one of the user's tokens spares nothing, or, as
    /// [`Keep::Session`], revokes nothing.
    fn revoke_sessions_except(
        &self,
        user: UserId,
        keep: Option<Keep<'_>>,
    ) -> impl std::future::Future<Output = AuthResult<Revoked>> + Send;

    /// How many sessions `user` holds besides the one on `device_id`: the
    /// distinct devices with a live full-scope login token, API keys and
    /// restricted or child tokens excluded, plus each live redeemed guest
    /// pass the user minted, which counts against its minter (ADR-0173 T8).
    /// What `MaxActiveSessions` caps (T68, V579).
    fn count_sessions_excluding_device(
        &self,
        user: UserId,
        device_id: &str,
    ) -> impl std::future::Future<Output = AuthResult<u32>> + Send;

    /// Records which app `token` signed in from (051 FR-801): a short,
    /// bounded label the sign-in path computed. Unknown token: `Ok`.
    fn set_token_client(
        &self,
        token: &str,
        client: &str,
    ) -> impl std::future::Future<Output = AuthResult<()>> + Send;

    /// Stamps `token` and every ancestor up to its session (a media token
    /// streaming for a session, a manage token minted from another), as
    /// used at `at_unix_secs` (051 FR-801);
    /// never moves a stamp back. The caller throttles: this is one write.
    /// Unknown token: `Ok`.
    fn touch_token(
        &self,
        token: &str,
        at_unix_secs: i64,
    ) -> impl std::future::Future<Output = AuthResult<()>> + Send;

    /// The devices `user` is signed in on (051 FR-801): one entry per
    /// `device_id` holding a live, full-scope, parentless token that is not
    /// an API key. Most recently used first.
    fn sessions_for(
        &self,
        user: UserId,
    ) -> impl std::future::Future<Output = AuthResult<Vec<SessionRecord>>> + Send;
}

/// One device a user is signed in on, as [`TokenStore::sessions_for`]
/// answers it. Never carries a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    pub device_id: String,
    /// The app its newest token signed in from; `None` before 051.
    pub client: Option<String>,
    /// When its newest token was issued, unix seconds.
    pub signed_in_at_unix_secs: i64,
    /// When any of its tokens was last used, unix seconds; `None` when
    /// none has been since 051 began recording it.
    pub last_used_unix_secs: Option<i64>,
}

/// What a revoke removed, read from the delete itself (`RETURNING`), so a
/// count or audit line never names a token a concurrent request took first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Revoked {
    /// Rows the delete removed (children cascading with a parent not
    /// counted).
    pub rows: u64,
    /// The live sessions among them, one per device, as
    /// [`TokenStore::sessions_for`] would have listed them: full-scope,
    /// parentless, unexpired, not API keys.
    pub sessions: Vec<SessionRecord>,
}

/// Per-token metadata exposed to admin endpoints. The actual token
/// string never leaves the auth backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenRecord {
    pub device_id: String,
    pub issued_at_unix_secs: i64,
}

/// High-level auth backend. Wraps a `UserStore` + password verifier.
/// `BuiltinAuth` in `pharos-server` is the canonical impl (Argon2).
pub trait AuthBackend: Send + Sync {
    fn authenticate(
        &self,
        name: &str,
        password: &SecretString,
    ) -> impl std::future::Future<Output = AuthResult<User>> + Send;
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn sched(day: &str, start: f64, end: f64) -> AccessSchedule {
        AccessSchedule {
            day_of_week: day.into(),
            start_hour: start,
            end_hour: end,
        }
    }

    // V578 — Jellyfin IsParentalScheduleAllowed.
    #[test]
    fn schedule_window_is_inclusive_and_day_groups_expand() {
        let s = sched("Monday", 9.0, 17.5);
        assert!(s.allows(1, 9.0) && s.allows(1, 17.5) && s.allows(1, 12.0));
        assert!(!s.allows(1, 8.99) && !s.allows(1, 17.51) && !s.allows(2, 12.0));
        let weekday = sched("Weekday", 0.0, 24.0);
        assert!((1..=5).all(|d| weekday.allows(d, 3.0)));
        assert!(!weekday.allows(0, 3.0) && !weekday.allows(6, 3.0));
        let weekend = sched("Weekend", 0.0, 24.0);
        assert!(weekend.allows(0, 3.0) && weekend.allows(6, 3.0) && !weekend.allows(3, 3.0));
        assert!((0..=6).all(|d| sched("Everyday", 0.0, 24.0).allows(d, 23.9)));
        assert!(
            !sched("Funday", 0.0, 24.0).allows(1, 1.0),
            "unknown day fails closed"
        );
    }

    #[test]
    fn no_schedules_always_allows_and_any_one_match_suffices() {
        let mut p = UserPolicy::default();
        assert!(p.within_access_schedule(3, 4.0));
        p.access_schedules = vec![sched("Monday", 9.0, 10.0), sched("Friday", 0.0, 24.0)];
        assert!(p.within_access_schedule(5, 4.0));
        assert!(p.within_access_schedule(1, 9.5));
        assert!(!p.within_access_schedule(1, 11.0));
        assert!(!p.within_access_schedule(2, 9.5));
    }

    #[test]
    fn user_id_new_is_unique() {
        let a = UserId::new();
        let b = UserId::new();
        assert_ne!(a, b);
    }

    #[test]
    fn auth_error_display() {
        assert_eq!(
            AuthError::InvalidCredentials.to_string(),
            "invalid credentials"
        );
        assert_eq!(AuthError::InvalidToken.to_string(), "invalid token");
    }

    #[test]
    fn user_record_strips_password_in_into_user() {
        let rec = UserRecord {
            id: UserId::new(),
            name: "ali".into(),
            password_hash: SecretString::new("$argon2id$..."),
            policy: UserPolicy {
                admin: true,
                ..Default::default()
            },
        };
        let user = rec.into_user();
        assert_eq!(user.name, "ali");
        assert!(user.policy.admin);
    }

    #[test]
    fn token_scope_stored_roundtrip() {
        let guest = TokenScope::Guest {
            pass: crate::guest_pass::GuestPassId::new(),
        };
        for scope in [
            TokenScope::Full,
            TokenScope::Playback,
            TokenScope::Media,
            guest,
        ] {
            let stored = scope.to_stored();
            let parsed = TokenScope::from_stored(stored.as_deref()).expect("roundtrip parse");
            assert_eq!(parsed, scope);
        }
        assert_eq!(
            TokenScope::from_stored(Some("full")).expect("parse full"),
            TokenScope::Full
        );
        assert!(TokenScope::from_stored(Some("bogus")).is_err());
        assert!(TokenScope::from_stored(Some("guest:")).is_err());
        assert!(TokenScope::from_stored(Some("guest:zz")).is_err());
        assert_eq!(guest.label(), "guest");
        assert!(guest.guest_pass().is_some());
        assert!(TokenScope::Full.guest_pass().is_none());
    }

    #[test]
    fn scope_labels_are_distinct() {
        let labels = [
            TokenScope::Full.label(),
            TokenScope::Playback.label(),
            TokenScope::Media.label(),
            TokenScope::Guest {
                pass: crate::guest_pass::GuestPassId::new(),
            }
            .label(),
        ];
        let set: std::collections::HashSet<_> = labels.iter().collect();
        assert_eq!(set.len(), labels.len());
    }
}
