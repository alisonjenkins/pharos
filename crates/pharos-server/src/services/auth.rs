//! Token to [`User`]: the decision every authenticated call on either API
//! makes, implemented once (V172).

use pharos_core::{AuthError, TokenScope, TokenSelector, TokenStore, User, UserId, UserStore};
use tokio::sync::broadcast;

use crate::state::{AppState, Stores};

/// Why a token did not yield a user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenRefusal {
    /// The store does not know the token.
    InvalidToken,
    /// The token resolved, but its user no longer exists.
    UserRevoked,
    /// The store could not answer (pool timeout, database down). Transient and
    /// ours, not the caller's: they keep their session and retry (B216).
    Unavailable(String),
    /// The token is live but restricted (a cast TV's
    /// [`TokenScope::Playback`]), and the caller needs a full credential: a
    /// restricted token reaches only the allowlisted HTTP routes (V229).
    ScopeRestricted,
    /// The user's access schedule is closed right now (V578). Jellyfin
    /// answers 403 here, not 401: the credential is fine, the hour is not.
    OutsideSchedule,
}

impl TokenRefusal {
    /// The `reason` label of `pharos_auth_rejected_total`.
    pub fn label(&self) -> &'static str {
        match self {
            TokenRefusal::InvalidToken => "invalid_token",
            TokenRefusal::UserRevoked => "user_revoked",
            TokenRefusal::Unavailable(_) => "store_unavailable",
            TokenRefusal::ScopeRestricted => "scope_restricted",
            TokenRefusal::OutsideSchedule => "outside_schedule",
        }
    }
}

/// Resolves a full-scope `token` to its user: one store call for an unknown
/// token, two for a known one. A restricted token (a cast TV's) is refused
/// with [`TokenRefusal::ScopeRestricted`]: every caller of this function
/// grants the user's whole account, and a restricted token may only reach the
/// routes [`scoped_user_for_token`]'s callers check it against.
pub async fn user_for_token(stores: &Stores, token: &str) -> Result<User, TokenRefusal> {
    let (user, scope) = scoped_user_for_token(stores, token).await?;
    if scope != TokenScope::Full {
        metrics::counter!("pharos_token_scope_refused_total", "scope" => scope.label())
            .increment(1);
        tracing::warn!(
            scope = scope.label(),
            user.id = %user.id,
            "token scope does not permit a full-account credential check; refusing"
        );
        return Err(TokenRefusal::ScopeRestricted);
    }
    Ok(user)
}

/// The credential a native session may be resumed with and kept on: a full
/// token's user, or a guest token's guest while its pass checks out
/// (ADR-0173), with the [`GuestCaller`](crate::services::guest_pass::GuestCaller)
/// the session then serves. Any other restricted token is refused as
/// [`user_for_token`] refuses it.
pub async fn session_credential(
    state: &AppState,
    token: &str,
) -> Result<(User, Option<crate::services::guest_pass::GuestCaller>), TokenRefusal> {
    let (user, scope) = scoped_user_for_token(&state.stores, token).await?;
    match scope {
        TokenScope::Full => Ok((user, None)),
        TokenScope::Guest { pass } => {
            let guest = crate::services::guest_pass::guest_caller(state, user, pass).await?;
            Ok((guest.user.clone(), Some(guest)))
        }
        TokenScope::Playback | TokenScope::Media => {
            metrics::counter!("pharos_token_scope_refused_total", "scope" => scope.label())
                .increment(1);
            tracing::warn!(
                scope = scope.label(),
                user.id = %user.id,
                "token scope does not permit a native session; refusing"
            );
            Err(TokenRefusal::ScopeRestricted)
        }
    }
}

/// [`user_for_token`], with the scope the token was issued with: what an
/// HTTP request checks its route against.
pub async fn scoped_user_for_token(
    stores: &Stores,
    token: &str,
) -> Result<(User, TokenScope), TokenRefusal> {
    let resolved = stores
        .resolve_scoped(token)
        .await
        .map_err(|e| classify(e, TokenRefusal::InvalidToken))?;
    let user = live_user(stores, resolved.user).await?;
    stamp_last_used(stores, token);
    Ok((user, resolved.scope))
}

/// [`user_for_token`] for a token known only by its
/// [`token_id`](TokenStore::token_id), as a play session holds it: refused
/// once that token is revoked or expired, or its user is gone or disabled.
/// [`user_for_token_id`], with the scope the token was issued with.
pub async fn scoped_user_for_token_id(
    stores: &Stores,
    id: &str,
) -> Result<(User, TokenScope), TokenRefusal> {
    let resolved = stores
        .resolve_scoped_token_id(id)
        .await
        .map_err(|e| classify(e, TokenRefusal::InvalidToken))?;
    let user = live_user(stores, resolved.user).await?;
    Ok((user, resolved.scope))
}

pub async fn user_for_token_id(stores: &Stores, id: &str) -> Result<User, TokenRefusal> {
    let uid = stores
        .resolve_token_id(id)
        .await
        .map_err(|e| classify(e, TokenRefusal::InvalidToken))?;
    live_user(stores, uid).await
}

pub(crate) async fn live_user(stores: &Stores, uid: UserId) -> Result<User, TokenRefusal> {
    let record = stores
        .get(uid)
        .await
        .map_err(|e| classify(e, TokenRefusal::UserRevoked))?;
    // A disabled user's tokens stop working, not only their password.
    if record.policy.is_disabled {
        return Err(TokenRefusal::UserRevoked);
    }
    // Jellyfin DefaultAuthorizationHandler: admins skip the schedule on a
    // request; everyone else is refused outside their windows (V578).
    if !record.policy.admin {
        let (weekday, hour) = crate::local_time::now_local();
        if !record.policy.within_access_schedule(weekday, hour) {
            return Err(TokenRefusal::OutsideSchedule);
        }
    }
    Ok(record.into_user())
}

/// Why a user who proved who they are was still refused a new session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginGate {
    /// Their access schedule is closed right now (V578).
    OutsideSchedule,
    /// They already hold `held` of at most `max` sessions (V579).
    SessionLimit { held: u32, max: u32 },
}

impl LoginGate {
    /// The `reason` label of `pharos_login_gated_total`.
    pub fn label(self) -> &'static str {
        match self {
            LoginGate::OutsideSchedule => "outside_schedule",
            LoginGate::SessionLimit { .. } => "session_limit",
        }
    }

    /// Jellyfin's `SecurityException` text for this refusal.
    pub fn message(self) -> &'static str {
        match self {
            LoginGate::OutsideSchedule => "User is not allowed access at this time.",
            LoginGate::SessionLimit { .. } => "User is at their maximum number of sessions.",
        }
    }
}

/// [`login_gate`] gave no verdict or refused.
#[derive(Debug)]
pub enum LoginGateError {
    Refused(LoginGate),
    /// The token store could not count the user's sessions; the login fails
    /// closed rather than skipping the cap.
    Store(AuthError),
}

impl From<LoginGate> for LoginGateError {
    fn from(gate: LoginGate) -> Self {
        Self::Refused(gate)
    }
}

impl From<LoginGateError> for PasswordLoginError {
    fn from(e: LoginGateError) -> Self {
        match e {
            LoginGateError::Refused(gate) => Self::Gated(gate),
            LoginGateError::Store(e) => Self::Issue(e),
        }
    }
}

impl From<LoginGateError> for QuickConnectLoginError {
    fn from(e: LoginGateError) -> Self {
        match e {
            LoginGateError::Refused(gate) => Self::Gated(gate),
            LoginGateError::Store(e) => Self::Unavailable(e.to_string()),
        }
    }
}

/// Entries kept before idle per-user locks are dropped from [`SessionSlots`].
const SESSION_SLOTS_PRUNE_AT: usize = 256;

/// One lock per user, so the session count and the token insert of a capped
/// login happen as a unit: two concurrent logins cannot both see room for
/// the last session (V579). In-process only, like [`Revocations`].
#[derive(Debug, Default)]
pub struct SessionSlots {
    locks:
        std::sync::Mutex<std::collections::HashMap<UserId, std::sync::Arc<tokio::sync::Mutex<()>>>>,
}

impl SessionSlots {
    async fn acquire(&self, user: UserId) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self
                .locks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if locks.len() >= SESSION_SLOTS_PRUNE_AT {
                // An entry nobody else holds or waits on is idle.
                locks.retain(|_, l| std::sync::Arc::strong_count(l) > 1);
            }
            std::sync::Arc::clone(locks.entry(user).or_default())
        };
        lock.lock_owned().await
    }
}

/// Proof a capped login's count still holds. Keep it alive until the token
/// is issued; dropping it lets the user's next login count.
#[derive(Debug)]
pub struct SessionSlot {
    _guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

/// The policy checks Jellyfin makes after a correct password and before it
/// issues a session (`UserManager.AuthenticateUser`, then
/// `SessionManager.AuthenticateNewSessionInternal`): the access schedule,
/// then `MaxActiveSessions`. Unlike a request, a login is gated for admins
/// too. Only called with a verified user, so the refusal can say why without
/// telling a guesser anything (V578, V579). `device_id` is the device the
/// new token is for: signing in again from a device that already has a
/// session does not count against the cap. For a capped user the returned
/// [`SessionSlot`] serialises this login's count with its token insert.
pub async fn login_gate(
    state: &AppState,
    user: &User,
    device_id: &str,
) -> Result<SessionSlot, LoginGateError> {
    let (weekday, hour) = crate::local_time::now_local();
    let capped = user.policy.max_active_sessions >= 1;
    let guard = if capped {
        Some(state.session_slots.acquire(user.id).await)
    } else {
        None
    };
    let held = if capped {
        state
            .stores
            .count_sessions_excluding_device(user.id, device_id)
            .await
            .map_err(LoginGateError::Store)?
    } else {
        0
    };
    login_gate_at(user, weekday, hour, held).map_err(LoginGateError::Refused)?;
    Ok(SessionSlot { _guard: guard })
}

fn login_gate_at(user: &User, weekday: u8, hour: f64, held: u32) -> Result<(), LoginGate> {
    let gate = if !user.policy.within_access_schedule(weekday, hour) {
        LoginGate::OutsideSchedule
    } else if let Some(max) = u32::try_from(user.policy.max_active_sessions)
        .ok()
        .filter(|max| *max >= 1 && held >= *max)
    {
        LoginGate::SessionLimit { held, max }
    } else {
        return Ok(());
    };
    metrics::counter!("pharos_login_gated_total", "reason" => gate.label()).increment(1);
    tracing::warn!(
        user.id = %user.id,
        reason = gate.label(),
        weekday,
        hour,
        "login refused by user policy"
    );
    Err(gate)
}

/// A backend failure is `Unavailable` whatever stage it hit; any other error
/// at that stage is `otherwise`.
fn classify(e: AuthError, otherwise: TokenRefusal) -> TokenRefusal {
    match e {
        AuthError::Backend(detail) => TokenRefusal::Unavailable(detail),
        _ => otherwise,
    }
}

/// Why a user's tokens may have stopped resolving. The label is the `cause`
/// of `pharos_auth_revocation_announced_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevokeCause {
    /// The caller signed out, revoking its own token.
    Logout,
    /// An admin deleted a device, revoking its tokens.
    DeviceDeleted,
    /// An admin revoked an API key.
    ApiKeyRevoked,
    /// The user was deleted.
    UserDeleted,
    /// The user's policy changed (it may now be disabled).
    PolicyChanged,
    /// The user's password changed, so tokens issued under the old one go.
    PasswordChanged,
    /// Too many wrong passwords disabled the account (V577).
    LockedOut,
    /// The account's owner signed one of their other devices out, or all
    /// of them (051 FR-802, ADR-0169).
    SignedOutByOwner,
    /// A guest pass the user minted ended (ADR-0173): its guest's token went
    /// with the pass's root.
    GuestPassEnded,
}

impl RevokeCause {
    pub fn label(self) -> &'static str {
        match self {
            RevokeCause::Logout => "logout",
            RevokeCause::DeviceDeleted => "device_deleted",
            RevokeCause::ApiKeyRevoked => "api_key_revoked",
            RevokeCause::UserDeleted => "user_deleted",
            RevokeCause::PolicyChanged => "policy_changed",
            RevokeCause::PasswordChanged => "password_changed",
            RevokeCause::LockedOut => "locked_out",
            RevokeCause::SignedOutByOwner => "signed_out_by_owner",
            RevokeCause::GuestPassEnded => "guest_pass_ended",
        }
    }

    /// Who ended a device's session, when this cause ends one that someone
    /// other than the device itself chose to end: the `by` of
    /// `pharos_session_revoked_total`. `None` for a device signing itself
    /// out, an API key, or a cause that removes no session token.
    pub fn session_revoked_by(self) -> Option<RevokedBy> {
        match self {
            RevokeCause::SignedOutByOwner => Some(RevokedBy::User),
            RevokeCause::PasswordChanged => Some(RevokedBy::PasswordChange),
            RevokeCause::DeviceDeleted => Some(RevokedBy::Admin),
            RevokeCause::Logout
            | RevokeCause::ApiKeyRevoked
            | RevokeCause::UserDeleted
            | RevokeCause::PolicyChanged
            | RevokeCause::LockedOut
            | RevokeCause::GuestPassEnded => None,
        }
    }
}

/// Who ended a device's session (051 G8). The label is the `by` of
/// `pharos_session_revoked_total`, a dashboard contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevokedBy {
    /// The account's owner, from another of their devices.
    User,
    /// A password change, which ends every other session (B235).
    PasswordChange,
    /// An admin, deleting the device.
    Admin,
}

impl RevokedBy {
    pub fn label(self) -> &'static str {
        match self {
            RevokedBy::User => "user",
            RevokedBy::PasswordChange => "password_change",
            RevokedBy::Admin => "admin",
        }
    }
}

/// Counts `pharos_session_revoked_total{by}` once per device whose session
/// went, and writes the audit line naming the account and each device
/// (051 G8 signal). `devices` are `(device_id, app)` as listed before the
/// revoke, so the line says what the owner saw.
pub fn record_sessions_revoked(
    account: &str,
    user: UserId,
    by: RevokedBy,
    devices: &[pharos_core::SessionRecord],
) {
    metrics::counter!("pharos_session_revoked_total", "by" => by.label())
        .increment(devices.len() as u64);
    for d in devices {
        tracing::info!(
            account,
            user_id = %user.0.simple(),
            device.id = %d.device_id,
            device.app = d.client.as_deref().unwrap_or("unknown"),
            by = by.label(),
            "audit: session revoked"
        );
    }
}

/// Announces a lockout the sign-in just caused and answers it as the plain
/// wrong password it looks like to the client: the account is now disabled,
/// so its open native sockets must re-check (V577). Any other refusal passes
/// through.
pub fn settle_lockout(
    state: &AppState,
    refusal: crate::auth::LoginRefusal,
) -> crate::auth::LoginRefusal {
    use crate::auth::LoginRefusal;
    match refusal {
        LoginRefusal::LockedOut(user) => {
            state.revocations.announce(user, RevokeCause::LockedOut);
            LoginRefusal::Invalid
        }
        other => other,
    }
}

/// Announced events a channel holds before a slow subscriber lags. A lagged
/// connection re-checks all its tokens, so overflow costs a lookup, never a
/// missed revocation.
const ANNOUNCE_CAPACITY: usize = 256;

/// Tells open native connections (T025) that some of a user's tokens may no
/// longer resolve. The message is a trigger, not a verdict: each of that
/// user's connections re-checks its own tokens against the store, so revoking
/// one device's token leaves the user's other devices connected. In-process
/// only: with more than one pharos replica, connections on the others still
/// wait for their timer (`revalidate_secs`).
#[derive(Debug, Clone)]
pub struct Revocations {
    tx: broadcast::Sender<UserId>,
}

impl Default for Revocations {
    fn default() -> Self {
        Self {
            tx: broadcast::channel(ANNOUNCE_CAPACITY).0,
        }
    }
}

impl Revocations {
    /// Counts and logs the announcement, then sends it to every subscriber.
    pub fn announce(&self, user: UserId, cause: RevokeCause) {
        metrics::counter!("pharos_auth_revocation_announced_total", "cause" => cause.label())
            .increment(1);
        // No subscribers is the normal case with the native API off.
        // Every open native connection subscribes, whoever its user.
        let subscribers = self.tx.send(user).unwrap_or(0);
        tracing::info!(
            user_id = %user.0,
            cause = cause.label(),
            subscribers,
            "auth: revocation announced"
        );
    }

    pub fn subscribe(&self) -> broadcast::Receiver<UserId> {
        self.tx.subscribe()
    }
}

/// How many Media tokens a revoke of `selector` is about to take with its
/// parents. Only feeds the metric and log: the database cascade removes them
/// whether or not this runs, so a failed count is `0`, never a failed revoke.
async fn count_children(
    state: &AppState,
    user: UserId,
    selector: TokenSelector<'_>,
    cause: RevokeCause,
) -> u64 {
    match state.stores.count_live_children(user, selector).await {
        Ok(n) => n,
        Err(e) => {
            tracing::warn!(
                user_id = %user.0,
                cause = cause.label(),
                error = %e,
                "auth: could not count child tokens before revoke"
            );
            0
        }
    }
}

/// Counts and logs the Media tokens that went with their parents
/// (`pharos_media_token_revoked_total{cause}`, B543).
fn record_children_revoked(user: UserId, cause: RevokeCause, children: u64) {
    metrics::counter!("pharos_media_token_revoked_total", "cause" => cause.label())
        .increment(children);
    if children > 0 {
        tracing::info!(
            user_id = %user.0,
            cause = cause.label(),
            children,
            "auth: media tokens revoked with their parent"
        );
    }
}

/// Revokes `user`'s `token` (idempotent) and announces the user.
pub async fn revoke_token(
    state: &AppState,
    user: UserId,
    token: &str,
    cause: RevokeCause,
) -> Result<(), AuthError> {
    let children = count_children(state, user, TokenSelector::Token(token), cause).await;
    state.stores.revoke(token).await?;
    record_children_revoked(user, cause, children);
    state.revocations.announce(user, cause);
    Ok(())
}

/// Revokes every token `user` holds for `device_id`; announces the user when
/// any went. Returns how many.
pub async fn revoke_device(
    state: &AppState,
    user: UserId,
    device_id: &str,
    cause: RevokeCause,
) -> Result<u64, AuthError> {
    Ok(revoke_device_sessions(state, user, device_id, cause)
        .await?
        .rows)
}

/// [`revoke_device`], answering what the delete itself removed: the
/// metric and audit line name only those sessions, so two racing revokes
/// never both count the same device.
pub async fn revoke_device_sessions(
    state: &AppState,
    user: UserId,
    device_id: &str,
    cause: RevokeCause,
) -> Result<pharos_core::Revoked, AuthError> {
    let children = count_children(state, user, TokenSelector::Device(device_id), cause).await;
    let revoked = state
        .stores
        .revoke_tokens_by_device(user, device_id)
        .await?;
    record_children_revoked(user, cause, children);
    if revoked.rows > 0 {
        // Connections close first; the audit line's account lookup after.
        state.revocations.announce(user, cause);
        record_revoked_sessions(state, user, cause, &revoked.sessions).await;
    }
    Ok(revoked)
}

/// [`revoke_device_sessions`] for a user signing out one of their own
/// devices from the session `caller` belongs to: the store removes nothing
/// unless that session is still live and on another device (checked in the
/// delete itself).
pub async fn revoke_device_sessions_for(
    state: &AppState,
    user: UserId,
    device_id: &str,
    caller: &str,
) -> Result<pharos_core::Revoked, AuthError> {
    let cause = RevokeCause::SignedOutByOwner;
    let children = count_children(state, user, TokenSelector::Device(device_id), cause).await;
    let revoked = state
        .stores
        .revoke_device_for(user, device_id, caller)
        .await?;
    if revoked.rows > 0 {
        record_children_revoked(user, cause, children);
        state.revocations.announce(user, cause);
        record_revoked_sessions(state, user, cause, &revoked.sessions).await;
    }
    Ok(revoked)
}

/// [`record_sessions_revoked`] for a revoke with `cause`, naming the account.
async fn record_revoked_sessions(
    state: &AppState,
    user: UserId,
    cause: RevokeCause,
    sessions: &[pharos_core::SessionRecord],
) {
    let Some(by) = cause.session_revoked_by() else {
        return;
    };
    if sessions.is_empty() {
        return;
    }
    let account = match state.stores.get(user).await {
        Ok(record) => record.name,
        // Deleted since: the id still names it.
        Err(_) => user.0.simple().to_string(),
    };
    record_sessions_revoked(&account, user, by, sessions);
}

/// How a native sign-in arrived. The label is the `transport` of
/// `pharos_native_login_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginTransport {
    /// `POST /pharos/session`, answered with the `pharos_session` cookie.
    Cookie,
    /// `Bootstrap.login` / `quickConnectPoll` over `/pharos/rpc`.
    Rpc,
}

impl LoginTransport {
    pub fn label(self) -> &'static str {
        match self {
            LoginTransport::Cookie => "cookie",
            LoginTransport::Rpc => "rpc",
        }
    }
}

/// How a native sign-in ended. The label is the `outcome` of
/// `pharos_native_login_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginOutcome {
    Ok,
    /// Wrong password, unknown or disabled user: one answer for all three.
    Invalid,
    /// Refused by the login throttle before any hash (V174).
    Throttled,
    /// The user or token store failed.
    Unavailable,
    /// A browser request from an origin not in `allowed_origins`, or none.
    OriginRefused,
    /// The password was right but the user holds the most connections they
    /// may (FR-010); no token was issued.
    Capped,
    /// The password was right but the user's policy (access schedule) forbids
    /// a session; no token was issued.
    Gated,
    /// A Quick Connect poll for a code nobody has authorized yet. Not
    /// counted: clients poll every few seconds.
    Pending,
}

impl LoginOutcome {
    pub fn label(self) -> &'static str {
        match self {
            LoginOutcome::Ok => "ok",
            LoginOutcome::Invalid => "invalid",
            LoginOutcome::Throttled => "throttled",
            LoginOutcome::Unavailable => "unavailable",
            LoginOutcome::OriginRefused => "origin_refused",
            LoginOutcome::Capped => "capped",
            LoginOutcome::Gated => "gated",
            LoginOutcome::Pending => "pending",
        }
    }
}

/// Counts one native sign-in attempt by transport, method and outcome.
pub fn record_login(transport: LoginTransport, method: &'static str, outcome: LoginOutcome) {
    metrics::counter!(
        "pharos_native_login_total",
        "transport" => transport.label(),
        "method" => method,
        "outcome" => outcome.label()
    )
    .increment(1);
}

/// Why [`password_login`] issued no token.
#[derive(Debug)]
pub enum PasswordLoginError {
    Refused(crate::auth::LoginRefusal),
    /// The password was right but the token could not be stored.
    Issue(AuthError),
    /// The password was right but `admit` refused the user: they hold
    /// `held` of at most `max` connections.
    Capped {
        held: u32,
        max: u32,
    },
    /// The password was right but the user's policy forbids a session now.
    Gated(LoginGate),
}

impl PasswordLoginError {
    pub fn outcome(&self) -> LoginOutcome {
        use crate::auth::LoginRefusal;
        match self {
            PasswordLoginError::Refused(LoginRefusal::Throttled(_)) => LoginOutcome::Throttled,
            PasswordLoginError::Refused(LoginRefusal::Invalid | LoginRefusal::LockedOut(_)) => {
                LoginOutcome::Invalid
            }
            PasswordLoginError::Refused(LoginRefusal::Backend(_))
            | PasswordLoginError::Issue(_) => LoginOutcome::Unavailable,
            PasswordLoginError::Capped { .. } => LoginOutcome::Capped,
            PasswordLoginError::Gated(_) => LoginOutcome::Gated,
        }
    }
}

/// The device a sign-in makes: its id, and the app it signed in from as
/// Settings → Devices shows it (051 FR-801).
#[derive(Debug, Clone, Copy)]
pub struct NewDevice<'a> {
    pub id: &'a str,
    pub client: &'a str,
}

/// A native password sign-in: the shared throttle checks the password
/// (V174), `admit` may still refuse the user (`Err((held, max))`, a
/// connection cap), then a device token is issued for `device_id` in the one
/// token store (ADR-0011). Counted and logged with its outcome either way;
/// a refused login issues no token.
pub async fn password_login(
    state: &AppState,
    transport: LoginTransport,
    name: &str,
    password: &pharos_core::SecretString,
    client_ip: std::net::IpAddr,
    device: NewDevice<'_>,
    admit: impl FnOnce(&User) -> Result<(), (u32, u32)>,
) -> Result<(User, pharos_core::AuthToken), PasswordLoginError> {
    let NewDevice {
        id: device_id,
        client,
    } = device;
    let result: Result<_, PasswordLoginError> = async {
        // An empty password is never a valid native credential: refuse it
        // before any hash, with the same answer as a wrong password (B271).
        if password.expose().is_empty() {
            tracing::warn!(
                transport = transport.label(),
                user = %name,
                client_ip = %client_ip,
                reason = "empty_password",
                "native login refused"
            );
            return Err(PasswordLoginError::Refused(
                crate::auth::LoginRefusal::Invalid,
            ));
        }
        let user = state
            .login_throttle
            .verify(&state.auth, name, password, client_ip)
            .await
            .map_err(|r| PasswordLoginError::Refused(settle_lockout(state, r)))?;
        let _slot = login_gate(state, &user, device_id).await?;
        admit(&user).map_err(|(held, max)| PasswordLoginError::Capped { held, max })?;
        let token = state
            .stores
            .issue(user.id, device_id)
            .await
            .map_err(PasswordLoginError::Issue)?;
        record_client(state, token.0.expose(), client).await;
        Ok((user, token))
    }
    .await;
    let outcome = match &result {
        Ok(_) => LoginOutcome::Ok,
        Err(e) => e.outcome(),
    };
    record_login(transport, "password", outcome);
    match &result {
        Ok((user, _)) => {
            tracing::info!(
                transport = transport.label(),
                user = %user.name,
                client_ip = %client_ip,
                device_id,
                "native login"
            );
            state.record_activity(
                &format!("{} logged in", user.name),
                "SessionStarted",
                Some(&user.id.0.simple().to_string()),
                Some("pharos"),
            );
        }
        Err(e) => tracing::info!(
            transport = transport.label(),
            outcome = outcome.label(),
            client_ip = %client_ip,
            error = ?e,
            "native login refused"
        ),
    }
    result
}

/// Startup check (B271): sets `pharos_users_empty_password` to the number of
/// accounts whose password is "", and says which ones. The argon2 checks run on
/// the blocking pool, so a large user table does not hold a worker.
pub async fn report_empty_password_accounts(
    state: actix_web::web::Data<AppState>,
) -> Result<(), AuthError> {
    let records = state.auth.users().list().await?;
    let checker = state.clone();
    let names =
        tokio::task::spawn_blocking(move || checker.auth.names_with_empty_password(&records))
            .await
            .map_err(|e| AuthError::Backend(format!("empty-password check task: {e}")))?;
    metrics::gauge!("pharos_users_empty_password").set(names.len() as f64);
    if names.is_empty() {
        tracing::info!(count = 0, "no account has an empty password");
    } else {
        tracing::warn!(
            count = names.len(),
            users = %names.join(", "),
            "accounts with an empty password: native sign-in refuses them; set a password"
        );
    }
    Ok(())
}

/// Revokes every session token `user` holds (API keys excepted) but `keep_token`; announces the user
/// when any went and logs how many. Returns the count.
pub async fn revoke_other_tokens(
    state: &AppState,
    user: UserId,
    keep_token: Option<&str>,
    cause: RevokeCause,
) -> Result<u64, AuthError> {
    let keep = keep_token.map(pharos_core::Keep::Token);
    Ok(revoke_other_sessions(state, user, keep, cause).await?.rows)
}

/// [`revoke_other_tokens`], answering what the delete itself removed. The
/// kept session (a child token keeps its parent) and its own media and
/// manage tokens stay; `keep` also says what happens when that session is
/// gone by then. `sessions` names other devices only, as the delete reads
/// them: an older token of the kept device goes too, but that device stays
/// signed in, so it is neither counted nor audited as revoked.
pub async fn revoke_other_sessions(
    state: &AppState,
    user: UserId,
    keep: Option<pharos_core::Keep<'_>>,
    cause: RevokeCause,
) -> Result<pharos_core::Revoked, AuthError> {
    let children = count_children(state, user, TokenSelector::AllExcept(keep), cause).await;
    let revoked = state.stores.revoke_sessions_except(user, keep).await?;
    record_children_revoked(user, cause, children);
    if revoked.rows > 0 {
        // Connections close first; the audit line's account is read after.
        state.revocations.announce(user, cause);
    }
    if revoked.rows > 0 {
        record_revoked_sessions(state, user, cause, &revoked.sessions).await;
    }
    tracing::info!(
        user_id = %user.0,
        cause = cause.label(),
        revoked = revoked.rows,
        sessions = revoked.sessions.len(),
        keep = keep.map_or("none", |k| if k.revokes_nothing_if_gone() {
            "session"
        } else {
            "token"
        }),
        "auth: user tokens revoked"
    );
    Ok(revoked)
}

/// Why [`change_own_password`] stored no new password, or did but could
/// not sign the user's other sessions out.
#[derive(Debug)]
pub enum ChangePasswordError {
    /// The new password is empty: no account may hold one (V211).
    EmptyNew,
    /// The current password was refused: wrong (or empty), throttled, or
    /// the user store could not check it.
    Refused(crate::auth::LoginRefusal),
    /// Hashing or storing the new password failed; the old one stands.
    Store(AuthError),
    /// The new password is stored, but the other sessions were not revoked.
    Revoke(AuthError),
}

/// A signed-in user changing their own password: the current one is
/// checked through the login throttle (V174), so a stolen session cannot
/// buy unthrottled guesses with it, the new one is stored in one update,
/// and every other session token the user holds is revoked (B235);
/// `keep_token`, the caller's own, survives. Returns how many went.
pub async fn change_own_password(
    state: &AppState,
    user: &User,
    current: &pharos_core::SecretString,
    new: &pharos_core::SecretString,
    client_ip: std::net::IpAddr,
    keep_token: &str,
) -> Result<u64, ChangePasswordError> {
    let result = async {
        // Both checked before the throttle, so a malformed request spends
        // no attempt; an empty current password is refused as a wrong one.
        if new.expose().is_empty() {
            return Err(ChangePasswordError::EmptyNew);
        }
        if current.expose().is_empty() {
            return Err(ChangePasswordError::Refused(
                crate::auth::LoginRefusal::Invalid,
            ));
        }
        state
            .login_throttle
            .verify_recheck(&state.auth, &user.name, current, client_ip)
            .await
            .map_err(ChangePasswordError::Refused)?;
        let hash = state
            .auth
            .hash_password_off_worker(new)
            .await
            .map_err(ChangePasswordError::Store)?;
        state
            .stores
            .set_password(user.id, hash)
            .await
            .map_err(ChangePasswordError::Store)?;
        revoke_other_tokens(
            state,
            user.id,
            Some(keep_token),
            RevokeCause::PasswordChanged,
        )
        .await
        .map_err(ChangePasswordError::Revoke)
    }
    .await;
    match &result {
        Ok(revoked) => tracing::info!(
            user = %user.name,
            client_ip = %client_ip,
            revoked,
            "password changed"
        ),
        Err(e) => tracing::warn!(
            user = %user.name,
            client_ip = %client_ip,
            error = ?e,
            "password change refused"
        ),
    }
    result
}

/// Why [`quick_connect_login`] issued no token.
#[derive(Debug)]
pub enum QuickConnectLoginError {
    /// No live request has this secret: never issued, expired, or already
    /// signed in.
    Unknown,
    /// The code has not been authorized yet; the client polls again.
    Pending,
    /// The authorizing user is disabled (V176); the code is spent.
    Disabled,
    /// `admit` refused the authorizing user (a connection cap); the code is
    /// kept, so a retry can still sign in.
    Capped { held: u32, max: u32 },
    /// The authorizing user's policy forbids a session now; the code is kept.
    Gated(LoginGate),
    /// The registry, user store or token store failed.
    Unavailable(String),
}

impl QuickConnectLoginError {
    pub fn outcome(&self) -> LoginOutcome {
        match self {
            Self::Unknown | Self::Disabled => LoginOutcome::Invalid,
            Self::Pending => LoginOutcome::Pending,
            Self::Capped { .. } => LoginOutcome::Capped,
            Self::Gated(_) => LoginOutcome::Gated,
            Self::Unavailable(_) => LoginOutcome::Unavailable,
        }
    }
}

/// A native Quick Connect sign-in: once a code is authorized, its secret is
/// spent (one-shot, as the Jellyfin finalize) and a token is issued to the
/// authorizer under the device id the request was initiated with. A
/// disabled authorizer gets none (V176). Counted under
/// `method="quick_connect"` and logged, except while the code is pending.
pub async fn quick_connect_login(
    state: &AppState,
    transport: LoginTransport,
    secret: &str,
    client: &str,
    admit: impl FnOnce(&User) -> Result<(), (u32, u32)>,
) -> Result<(User, pharos_core::AuthToken), QuickConnectLoginError> {
    use crate::quick_connect::QcMsg;
    use QuickConnectLoginError as E;
    let result: Result<_, E> = async {
        let ask = |consume: bool| async move {
            let (reply, rx) = tokio::sync::oneshot::channel();
            let secret = secret.to_owned();
            let msg = if consume {
                QcMsg::Consume { secret, reply }
            } else {
                QcMsg::Connect { secret, reply }
            };
            state
                .quick_connect
                .tx
                .send(msg)
                .await
                .map_err(|e| E::Unavailable(e.to_string()))?;
            rx.await.map_err(|e| E::Unavailable(e.to_string()))
        };
        // A read first, so a pending code is told apart from an unknown one.
        let entry = ask(false).await?.ok_or(E::Unknown)?;
        let by = entry.authorized_by.ok_or(E::Pending)?;
        let record = state
            .stores
            .get(by)
            .await
            .map_err(|e| E::Unavailable(e.to_string()))?;
        if record.policy.is_disabled {
            // Spend the code, as the Jellyfin finalize does.
            if let Err(e) = ask(true).await {
                tracing::warn!(error = ?e, "quick connect: could not spend a disabled user's code");
            }
            return Err(E::Disabled);
        }
        let user = record.into_user();
        let _slot = login_gate(state, &user, &entry.device_id).await?;
        admit(&user).map_err(|(held, max)| E::Capped { held, max })?;
        // One-shot: of two racing polls, only one consumes the entry.
        let entry = ask(true).await?.ok_or(E::Unknown)?;
        let token = state
            .stores
            .issue(user.id, &entry.device_id)
            .await
            .map_err(|e| E::Unavailable(e.to_string()))?;
        record_client(state, token.0.expose(), client).await;
        Ok((user, token))
    }
    .await;
    match &result {
        Err(E::Pending) => {}
        Ok((user, _)) => {
            record_login(transport, "quick_connect", LoginOutcome::Ok);
            tracing::info!(
                transport = transport.label(),
                user = %user.name,
                "native quick connect login"
            );
            state.record_activity(
                &format!("{} logged in via Quick Connect", user.name),
                "SessionStarted",
                Some(&user.id.0.simple().to_string()),
                Some("pharos"),
            );
        }
        Err(e) => {
            record_login(transport, "quick_connect", e.outcome());
            tracing::info!(
                transport = transport.label(),
                outcome = e.outcome().label(),
                error = ?e,
                "native quick connect login refused"
            );
        }
    }
    result
}

/// How long a token's "last used" stamp may lag (051 FR-801): one write per
/// token per this many seconds, however many requests it makes.
pub const LAST_USED_GRANULARITY_SECS: i64 = 300;

/// Tokens stamped this process within [`LAST_USED_GRANULARITY_SECS`], by
/// token id (the hash, never the secret). Past this many it is pruned of
/// stale entries, and emptied when every entry is fresh, so it never holds
/// more than this many.
const LAST_USED_REMEMBERED: usize = 4_096;

static LAST_USED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, i64>>> =
    std::sync::LazyLock::new(Default::default);

/// Whether `token_id` is due a stamp at `now`, remembering that it got one.
fn last_used_due(token_id: &str, now: i64) -> bool {
    let Ok(mut seen) = LAST_USED.lock() else {
        return false;
    };
    due_and_remember(&mut seen, token_id, now, LAST_USED_REMEMBERED)
}

/// [`last_used_due`] over `seen`, which never holds more than `cap`: past it,
/// stale entries are pruned, and when every entry is still fresh (a burst
/// of one-off tokens) the new token is neither remembered nor stamped,
/// counted as outcome="skipped". The fresh entries keep throttling their
/// tokens, so writes stay bounded; the skipped token's "last used" waits
/// for room, as the stamp is a hint.
fn due_and_remember(
    seen: &mut std::collections::HashMap<String, i64>,
    token_id: &str,
    now: i64,
    cap: usize,
) -> bool {
    if seen
        .get(token_id)
        .is_some_and(|at| now.saturating_sub(*at) < LAST_USED_GRANULARITY_SECS)
    {
        return false;
    }
    if seen.len() >= cap {
        seen.retain(|_, at| now.saturating_sub(*at) < LAST_USED_GRANULARITY_SECS);
        if seen.len() >= cap {
            metrics::counter!("pharos_token_last_used_total", "outcome" => "skipped").increment(1);
            return false;
        }
    }
    seen.insert(token_id.to_owned(), now);
    true
}

fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Stamps a token that just resolved as used, at most once per
/// [`LAST_USED_GRANULARITY_SECS`] (051 FR-801), in a task of its own: the
/// request never waits on the write, so a slow or locked database delays
/// "last used", never authentication. Counted by outcome in
/// `pharos_token_last_used_total{outcome}`; a failed stamp is logged: "last
/// used" is a hint, not a gate.
fn stamp_last_used(stores: &Stores, token: &str) {
    let now = now_unix_secs();
    if !last_used_due(&stores.token_id(token), now) {
        return;
    }
    let stores = stores.clone();
    let token = token.to_owned();
    tokio::spawn(async move {
        let outcome = match stores.touch_token(&token, now).await {
            Ok(()) => "written",
            Err(e) => {
                tracing::warn!(error = %e, "auth: could not stamp a token as used");
                "failed"
            }
        };
        metrics::counter!("pharos_token_last_used_total", "outcome" => outcome).increment(1);
    });
}

/// What app a sign-in came from, as Settings → Devices shows it (051
/// FR-801): browser and system read from the `User-Agent`, from a small
/// fixed set, so neither the raw header nor anything unbounded is stored.
/// `fallback` names the app when there is no header to read.
pub fn client_from_user_agent(user_agent: Option<&str>, fallback: &str) -> String {
    let Some(ua) = user_agent.map(str::trim).filter(|ua| !ua.is_empty()) else {
        return fallback.to_owned();
    };
    if ua.contains("Kobo") {
        return "Kobo".to_owned();
    }
    let tv = [
        "Android TV",
        "AFT",
        "SHIELD",
        "BRAVIA",
        "SmartTV",
        "GoogleTV",
        "; TV",
    ]
    .iter()
    .any(|m| ua.contains(m));
    let system = if tv {
        "Android TV"
    } else if ua.contains("Android") {
        "Android"
    } else if ua.contains("iPhone") || ua.contains("iPad") {
        "iOS"
    } else if ua.contains("CrOS") {
        "ChromeOS"
    } else if ua.contains("Windows") {
        "Windows"
    } else if ua.contains("Mac OS X") || ua.contains("Macintosh") {
        "macOS"
    } else if ua.contains("Linux") {
        "Linux"
    } else {
        ""
    };
    let browser = if ua.contains("; wv)") {
        // An app's own web view: the app, not a browser, signed in.
        "Pharos app"
    } else if ua.contains("Edg/") {
        "Edge"
    } else if ua.contains("Firefox/") {
        "Firefox"
    } else if ua.contains("OPR/") {
        "Opera"
    } else if ua.contains("Chrome/") || ua.contains("Chromium/") {
        "Chrome"
    } else if ua.contains("Safari/") {
        "Safari"
    } else {
        fallback
    };
    if system.is_empty() {
        browser.to_owned()
    } else {
        format!("{browser} on {system}")
    }
}

/// What a Jellyfin client called itself at sign-in (`Client` and `Device`
/// of its authorization header), cleaned for Settings → Devices: control
/// characters dropped, each part cut to 32 characters.
pub fn client_from_jellyfin(client: Option<&str>, device: Option<&str>) -> String {
    let clean = |s: Option<&str>| -> String {
        s.unwrap_or_default()
            .chars()
            .filter(|c| !c.is_control())
            .take(32)
            .collect::<String>()
            .trim()
            .to_owned()
    };
    match (clean(client), clean(device)) {
        (c, d) if c.is_empty() && d.is_empty() => "Jellyfin app".to_owned(),
        (c, d) if d.is_empty() => c,
        (c, d) if c.is_empty() => d,
        (c, d) => format!("{c} on {d}"),
    }
}

/// Records the app a fresh sign-in token came from. A failure is logged:
/// the sign-in stands, its device shows no app.
pub async fn record_client(state: &AppState, token: &str, client: &str) {
    if let Err(e) = state.stores.set_token_client(token, client).await {
        tracing::warn!(client, error = %e, "auth: could not record the app a sign-in came from");
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    /// B216: a store that could not answer is not a bad token.
    #[test]
    fn a_backend_failure_is_unavailable_and_anything_else_is_the_stage_refusal() {
        assert_eq!(
            classify(
                AuthError::Backend("pool timed out".into()),
                TokenRefusal::InvalidToken
            ),
            TokenRefusal::Unavailable("pool timed out".into())
        );
        for e in [
            AuthError::InvalidToken,
            AuthError::UserNotFound,
            AuthError::InvalidCredentials,
        ] {
            assert_eq!(
                classify(e, TokenRefusal::UserRevoked),
                TokenRefusal::UserRevoked
            );
        }
    }

    #[test]
    fn login_labels_are_distinct() {
        let outcomes = [
            LoginOutcome::Ok,
            LoginOutcome::Invalid,
            LoginOutcome::Throttled,
            LoginOutcome::Unavailable,
            LoginOutcome::OriginRefused,
            LoginOutcome::Capped,
            LoginOutcome::Pending,
        ];
        let unique: std::collections::HashSet<_> = outcomes.iter().map(|o| o.label()).collect();
        assert_eq!(unique.len(), outcomes.len());
        assert_ne!(LoginTransport::Cookie.label(), LoginTransport::Rpc.label());
    }

    #[test]
    fn revoke_cause_labels_are_distinct() {
        let causes = [
            RevokeCause::Logout,
            RevokeCause::DeviceDeleted,
            RevokeCause::ApiKeyRevoked,
            RevokeCause::UserDeleted,
            RevokeCause::PolicyChanged,
            RevokeCause::PasswordChanged,
            RevokeCause::LockedOut,
            RevokeCause::SignedOutByOwner,
            RevokeCause::GuestPassEnded,
        ];
        let unique: std::collections::HashSet<_> = causes.iter().map(|c| c.label()).collect();
        assert_eq!(unique.len(), causes.len());
    }

    /// 051 G8: the `by` labels are the dashboard's, and only a cause that
    /// ends someone else's device session counts.
    #[test]
    fn session_revoked_by_labels_are_the_dashboards() {
        let by = [RevokedBy::User, RevokedBy::PasswordChange, RevokedBy::Admin];
        let labels: Vec<_> = by.iter().map(|b| b.label()).collect();
        assert_eq!(labels, ["user", "password_change", "admin"]);
        assert_eq!(
            RevokeCause::SignedOutByOwner.session_revoked_by(),
            Some(RevokedBy::User)
        );
        assert_eq!(
            RevokeCause::PasswordChanged.session_revoked_by(),
            Some(RevokedBy::PasswordChange)
        );
        assert_eq!(
            RevokeCause::DeviceDeleted.session_revoked_by(),
            Some(RevokedBy::Admin)
        );
        for own_or_none in [
            RevokeCause::Logout,
            RevokeCause::ApiKeyRevoked,
            RevokeCause::LockedOut,
        ] {
            assert_eq!(own_or_none.session_revoked_by(), None, "{own_or_none:?}");
        }
    }

    #[test]
    fn last_used_is_written_once_per_window_per_token() {
        let now = 1_900_000_000;
        assert!(last_used_due("g8-a", now));
        assert!(!last_used_due("g8-a", now + 1));
        assert!(last_used_due("g8-b", now + 1), "another token is its own");
        assert!(!last_used_due("g8-a", now + LAST_USED_GRANULARITY_SECS - 1));
        assert!(last_used_due("g8-a", now + LAST_USED_GRANULARITY_SECS));
    }

    /// CodeRabbit on batch #1618: the map never grows past its cap, and a
    /// full map of fresh entries keeps them, so those tokens stay throttled
    /// (clearing it let every token write again). A token over the cap is
    /// skipped until an entry goes stale. Disarm check: with the clear
    /// back, t0 is due again at once.
    #[test]
    fn the_last_used_map_never_grows_past_its_cap() {
        let mut seen = std::collections::HashMap::new();
        let now = 1_900_000_000;
        for i in 0..4 {
            assert!(due_and_remember(&mut seen, &format!("t{i}"), now, 4));
        }
        for i in 4..10 {
            assert!(
                !due_and_remember(&mut seen, &format!("t{i}"), now, 4),
                "t{i}"
            );
            assert_eq!(seen.len(), 4);
        }
        assert!(
            !due_and_remember(&mut seen, "t0", now + 1, 4),
            "t0 still throttled"
        );
        let later = now + LAST_USED_GRANULARITY_SECS;
        assert!(
            due_and_remember(&mut seen, "t9", later, 4),
            "room once stale"
        );
        assert!(seen.len() <= 4);
    }

    #[test]
    fn a_user_agent_names_the_browser_and_system_from_a_fixed_set() {
        let cases = [
            (
                "Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0",
                "Firefox on Linux",
            ),
            (
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0 Safari/537.36 Edg/140.0",
                "Edge on Windows",
            ),
            (
                "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0 Mobile Safari/537.36",
                "Chrome on Android",
            ),
            (
                "Mozilla/5.0 (Linux; Android 11; SHIELD Android TV; wv) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/140.0 Safari/537.36",
                "Pharos app on Android TV",
            ),
            (
                "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1",
                "Safari on iOS",
            ),
            ("Mozilla/5.0 (Linux; U; Kobo Libra) AppleWebKit", "Kobo"),
            ("curl/8.0", "Web browser"),
        ];
        for (ua, want) in cases {
            assert_eq!(
                client_from_user_agent(Some(ua), "Web browser"),
                want,
                "{ua}"
            );
        }
        assert_eq!(client_from_user_agent(None, "Pharos app"), "Pharos app");
        assert_eq!(
            client_from_user_agent(Some("  "), "Pharos app"),
            "Pharos app"
        );
    }

    #[test]
    fn a_jellyfin_client_is_named_by_its_header_cleaned() {
        assert_eq!(
            client_from_jellyfin(Some("Jellyfin Web"), Some("Firefox")),
            "Jellyfin Web on Firefox"
        );
        assert_eq!(client_from_jellyfin(Some("Infuse"), None), "Infuse");
        assert_eq!(client_from_jellyfin(None, None), "Jellyfin app");
        let long = client_from_jellyfin(Some(&"x".repeat(100)), Some("a\nb"));
        assert_eq!(long, format!("{} on ab", "x".repeat(32)));
    }

    /// The announcement is queryable: an operator can see revocations happen
    /// without a native connection open to notice them.
    #[test]
    fn an_announcement_is_counted_by_cause_and_reaches_subscribers() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let bus = Revocations::default();
        let mut rx = bus.subscribe();
        let user = UserId::new();
        metrics::with_local_recorder(&recorder, || bus.announce(user, RevokeCause::Logout));
        assert_eq!(rx.try_recv().unwrap(), user);
        let counted = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find(|(k, ..)| {
                k.key().name() == "pharos_auth_revocation_announced_total"
                    && k.key()
                        .labels()
                        .any(|l| l.key() == "cause" && l.value() == "logout")
            });
        assert!(
            matches!(counted, Some((.., DebugValue::Counter(1)))),
            "{counted:?}"
        );
    }

    /// `pharos_login_gated_total{reason}` is a dashboard contract: one
    /// distinct label per gate, and each refusal bumps its own series.
    #[test]
    fn login_gate_labels_are_distinct_and_each_refusal_is_counted() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let gates = [
            LoginGate::OutsideSchedule,
            LoginGate::SessionLimit { held: 1, max: 1 },
        ];
        let labels: std::collections::HashSet<_> = gates.iter().map(|g| g.label()).collect();
        assert_eq!(labels.len(), gates.len());

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        metrics::with_local_recorder(&recorder, || {
            let mut user = User {
                id: UserId::new(),
                name: "u".into(),
                policy: pharos_core::UserPolicy::default(),
                has_password: true,
            };
            user.policy.max_active_sessions = 1;
            // Open all week, and one session held: only the cap refuses.
            assert!(matches!(
                login_gate_at(&user, 3, 12.0, 1),
                Err(LoginGate::SessionLimit { .. })
            ));
            user.policy.access_schedules = vec![pharos_core::AccessSchedule {
                day_of_week: "Everyday".into(),
                start_hour: 1.0,
                end_hour: 1.5,
            }];
            assert!(matches!(
                login_gate_at(&user, 3, 12.0, 0),
                Err(LoginGate::OutsideSchedule)
            ));
        });
        let snapshot = snapshotter.snapshot().into_vec();
        for gate in gates {
            let counted = snapshot.iter().find(|(k, ..)| {
                k.key().name() == "pharos_login_gated_total"
                    && k.key()
                        .labels()
                        .any(|l| l.key() == "reason" && l.value() == gate.label())
            });
            assert!(
                matches!(counted, Some((.., DebugValue::Counter(1)))),
                "{}: {counted:?}",
                gate.label()
            );
        }
    }

    #[test]
    fn refusal_labels_are_distinct() {
        let labels = [
            TokenRefusal::InvalidToken.label(),
            TokenRefusal::UserRevoked.label(),
            TokenRefusal::Unavailable(String::new()).label(),
            TokenRefusal::ScopeRestricted.label(),
            TokenRefusal::OutsideSchedule.label(),
        ];
        let unique: std::collections::HashSet<_> = labels.iter().collect();
        assert_eq!(unique.len(), labels.len());
    }

    #[actix_web::test]
    async fn an_unknown_token_is_invalid() {
        let stores = Stores::connect("sqlite::memory:").await.unwrap();
        assert_eq!(
            user_for_token(&stores, "nope").await.unwrap_err(),
            TokenRefusal::InvalidToken
        );
    }

    #[actix_web::test]
    async fn a_disabled_users_token_is_refused() {
        use pharos_core::{SecretString, TokenStore, UserId, UserPolicy, UserRecord, UserStore};
        let stores = Stores::connect("sqlite::memory:").await.unwrap();
        let hash = crate::auth::BuiltinAuth::new(stores.clone())
            .hash_password(&SecretString::new("p"))
            .unwrap();
        let id = UserId::new();
        stores
            .create(UserRecord {
                id,
                name: "off".into(),
                password_hash: hash,
                policy: UserPolicy {
                    is_disabled: true,
                    ..Default::default()
                },
            })
            .await
            .unwrap();
        let token = stores.issue(id, "dev").await.unwrap();
        assert_eq!(
            user_for_token(&stores, token.0.expose()).await.unwrap_err(),
            TokenRefusal::UserRevoked
        );
    }

    /// A cast TV's playback token is refused wherever a full credential is
    /// checked (the native API's resume, session calls and socket re-check
    /// all use `user_for_token`), and the refusal is counted; the scoped
    /// lookup still resolves it for the allowlisted HTTP routes (V229).
    #[actix_web::test]
    async fn a_playback_token_is_not_a_full_credential() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        use pharos_core::{SecretString, TokenStore, UserId, UserPolicy, UserRecord, UserStore};
        let stores = Stores::connect("sqlite::memory:").await.unwrap();
        let hash = crate::auth::BuiltinAuth::new(stores.clone())
            .hash_password(&SecretString::new("p"))
            .unwrap();
        let id = UserId::new();
        stores
            .create(UserRecord {
                id,
                name: "owner".into(),
                password_hash: hash,
                policy: UserPolicy::default(),
            })
            .await
            .unwrap();
        let playback = stores
            .issue_with_ttl(id, "cast:Den", 3600, TokenScope::Playback)
            .await
            .unwrap()
            .secret;
        let full = stores.issue(id, "web").await.unwrap();

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let refused = {
            let _guard = metrics::set_default_local_recorder(&recorder);
            user_for_token(&stores, playback.0.expose()).await
        };
        assert_eq!(refused.unwrap_err(), TokenRefusal::ScopeRestricted);
        let counted = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find(|(k, ..)| {
                k.key().name() == "pharos_token_scope_refused_total"
                    && k.key()
                        .labels()
                        .any(|l| l.key() == "scope" && l.value() == "playback")
            });
        assert!(
            matches!(counted, Some((.., DebugValue::Counter(1)))),
            "{counted:?}"
        );

        assert_eq!(
            user_for_token(&stores, full.0.expose()).await.unwrap().id,
            id
        );
        let (user, scope) = scoped_user_for_token(&stores, playback.0.expose())
            .await
            .unwrap();
        assert_eq!((user.id, scope), (id, TokenScope::Playback));
    }
}
