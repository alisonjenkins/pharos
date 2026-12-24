//! `BuiltinAuth` — verifies passwords against an Argon2id hash stored in
//! a `UserStore`. The store sees the *hash*, not the plaintext, so the
//! domain layer never needs `argon2` as a dependency (V12).

use crate::config::LoginThrottleConfig;
use argon2::{
    password_hash::{phc::PasswordHash, PasswordHasher, PasswordVerifier},
    Argon2,
};
use pharos_core::{
    AuthBackend, AuthError, AuthResult, FailedLogins, SecretString, User, UserId, UserPolicy,
    UserRecord, UserStore,
};

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

/// Result of [`BuiltinAuth::create_user`] — distinguishes a fresh create
/// from an idempotent no-op so the caller can report accurately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateUserOutcome {
    Created,
    AlreadyExists,
}

/// Result of [`BuiltinAuth::enable_user`]: whether the account was disabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnableUserOutcome {
    Enabled,
    AlreadyEnabled,
}

/// The way back from a lockout that left no administrator able to sign in,
/// named in the lockout's log line for an admin account (V577).
pub const RECOVERY_HINT: &str = "if no other administrator can sign in, run \
     `pharos admin enable-user --name <name>` on the host";

pub struct BuiltinAuth<U: UserStore> {
    users: U,
    argon: Argon2<'static>,
    /// PHC hash of a constant, made with `argon` up front (a lazy hash would
    /// make the first unknown-user login slower than the rest), so an
    /// unknown-user login verifies at the same cost as a real one.
    dummy_hash: String,
}

/// Used only if hashing the dummy fails at startup: the same constant hashed
/// with `Argon2::default()`'s parameters (argon2id, m=19456, t=2, p=1), which
/// a verify reads from the string itself.
const FALLBACK_DUMMY_HASH: &str =
    "$argon2id$v=19$m=19456,t=2,p=1$cGhhcm9zZHVtbXlzYWx0MA$EKDomuO8hGAGCl/dbiaNGLsNHz0FAvuuDQQ8+KYw65c";
const DUMMY_PASSWORD: &[u8] = b"pharos-dummy-password";

/// Each hash or verify allocates `Argon2::default()`'s 19 MiB; four at once keep
/// the peak near 76 MiB however many logins or password changes arrive.
const MAX_CONCURRENT_VERIFIES: usize = 4;
/// How long a login waits for a verify slot before it is refused as busy.
const VERIFY_QUEUE_TIMEOUT: Duration = Duration::from_secs(5);

/// One for the whole process, not per `BuiltinAuth`: handlers build one per
/// request, and a per-instance bound would bound nothing.
static VERIFY_SLOTS: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(MAX_CONCURRENT_VERIFIES)));

/// Outcome of work that was given a slot. `Busy` means no slot freed in time.
enum Bounded<T> {
    Done(T),
    Busy,
}

fn busy_refusal() -> AuthError {
    AuthError::Backend("password check busy".into())
}

/// Counts an argon2 hash or verify while it runs on a blocking thread. Drop
/// runs on panic too, so the gauge cannot drift upward.
struct InFlight;

impl InFlight {
    fn enter() -> Self {
        metrics::gauge!("pharos_password_verify_in_flight").increment(1.0);
        Self
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        metrics::gauge!("pharos_password_verify_in_flight").decrement(1.0);
    }
}

/// Runs on a blocking thread. Argon2 picks a fresh random salt of the
/// recommended length (password-hash's `getrandom` feature), so no salt is
/// passed in.
fn hash_blocking(argon: &Argon2<'static>, password: &SecretString) -> AuthResult<SecretString> {
    let hash = argon
        .hash_password(password.expose().as_bytes())
        .map_err(|e| AuthError::Backend(format!("hash: {e}")))?
        .to_string();
    Ok(SecretString::new(hash))
}

/// Runs on a blocking thread. `Ok(false)` is a wrong password; a hash that
/// does not parse is a backend fault, not a wrong guess.
fn verify_blocking(
    argon: &Argon2<'static>,
    hash: &str,
    password: &SecretString,
) -> AuthResult<bool> {
    let parsed =
        PasswordHash::new(hash).map_err(|e| AuthError::Backend(format!("parse hash: {e}")))?;
    Ok(argon
        .verify_password(password.expose().as_bytes(), &parsed)
        .is_ok())
}

impl<U: UserStore> BuiltinAuth<U> {
    pub fn new(users: U) -> Self {
        let argon = Argon2::default();
        let dummy_hash = argon
            .hash_password(DUMMY_PASSWORD)
            .map(|h| h.to_string())
            .unwrap_or_else(|e| {
                tracing::error!(error = %e, "auth: hashing the dummy password failed; using the built-in one");
                FALLBACK_DUMMY_HASH.to_owned()
            });
        Self {
            users,
            argon,
            dummy_hash,
        }
    }

    pub fn users(&self) -> &U {
        &self.users
    }

    /// Hash a plaintext password with a fresh random salt. Use this to
    /// build a `UserRecord` before calling `UserStore::create`.
    ///
    /// Blocks the calling thread for the whole hash. Async callers use
    /// [`Self::hash_password_off_worker`]; this one is for the CLI and tests.
    pub fn hash_password(&self, password: &SecretString) -> AuthResult<SecretString> {
        hash_blocking(&self.argon, password)
    }

    /// Hash on a blocking thread under the same slot bound as verify (B280),
    /// so password changes and logins draw on one memory budget.
    pub async fn hash_password_off_worker(
        &self,
        password: &SecretString,
    ) -> AuthResult<SecretString> {
        self.hash_password_with(password, &VERIFY_SLOTS, VERIFY_QUEUE_TIMEOUT)
            .await
    }

    /// The injection seam for [`Self::hash_password_off_worker`]: tests pass
    /// their own slot pool and wait.
    async fn hash_password_with(
        &self,
        password: &SecretString,
        slots: &Arc<Semaphore>,
        wait: Duration,
    ) -> AuthResult<SecretString> {
        let argon = self.argon.clone();
        let password = password.clone();
        match Self::run_bounded(slots, wait, move || hash_blocking(&argon, &password)).await? {
            Bounded::Busy => Err(busy_refusal()),
            Bounded::Done(hash) => hash,
        }
    }

    /// The names of the records whose stored hash accepts the empty password
    /// (B271). One argon2 verify per record, so callers keep it off the async
    /// workers. A hash that does not parse is skipped with a warning: it is not
    /// an empty password, and one bad row must not hide the rest.
    pub fn names_with_empty_password(&self, records: &[UserRecord]) -> Vec<String> {
        records
            .iter()
            .filter(|r| match PasswordHash::new(r.password_hash.expose()) {
                Ok(parsed) => self.argon.verify_password(b"", &parsed).is_ok(),
                Err(e) => {
                    tracing::warn!(user = %r.name, error = %e, "auth: stored hash does not parse; skipped in the empty-password check");
                    false
                }
            })
            .map(|r| r.name.clone())
            .collect()
    }

    /// Runs `work` on a blocking thread while holding one slot of `slots`, so
    /// every argon2 call (hash or verify) shares the same memory bound. A
    /// caller that gets no slot within `wait` is refused as `Busy` rather than
    /// queued without bound.
    async fn run_bounded<T, F>(
        slots: &Arc<Semaphore>,
        wait: Duration,
        work: F,
    ) -> AuthResult<Bounded<T>>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let started = Instant::now();
        let permit = match tokio::time::timeout(wait, slots.clone().acquire_owned()).await {
            Ok(Ok(permit)) => permit,
            Ok(Err(_closed)) => {
                return Err(AuthError::Backend("password check unavailable".into()))
            }
            Err(_elapsed) => {
                let waited_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                metrics::counter!("pharos_password_verify_busy_total").increment(1);
                tracing::warn!(waited_ms, "password check busy: refused");
                return Ok(Bounded::Busy);
            }
        };
        let verdict = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let _in_flight = InFlight::enter();
            work()
        })
        .await
        .map_err(|e| AuthError::Backend(format!("password check task: {e}")))?;
        Ok(Bounded::Done(verdict))
    }

    /// Verify on a blocking thread under the slot bound (see [`Self::run_bounded`]).
    async fn verify_off_worker(
        &self,
        hash: &str,
        password: &SecretString,
        slots: &Arc<Semaphore>,
        wait: Duration,
    ) -> AuthResult<Bounded<AuthResult<bool>>> {
        let argon = self.argon.clone();
        let hash = hash.to_owned();
        let password = password.clone();
        Self::run_bounded(slots, wait, move || {
            verify_blocking(&argon, &hash, &password)
        })
        .await
    }

    /// Burn one argon2 verify so an unknown username costs what a known one
    /// does (V177). The result is irrelevant and ignored; only a busy refusal
    /// reaches the caller.
    async fn dummy_verify(
        &self,
        password: &SecretString,
        slots: &Arc<Semaphore>,
        wait: Duration,
    ) -> AuthResult<()> {
        match self
            .verify_off_worker(&self.dummy_hash, password, slots, wait)
            .await?
        {
            Bounded::Busy => Err(busy_refusal()),
            Bounded::Done(Ok(_)) => {
                metrics::counter!("pharos_auth_dummy_verify_total").increment(1);
                Ok(())
            }
            // Unknown usernames answer faster than known ones until fixed.
            Bounded::Done(Err(e)) => {
                tracing::error!(error = %e, "auth: dummy argon2 hash unusable");
                Ok(())
            }
        }
    }

    async fn authenticate_with(
        &self,
        name: &str,
        password: &SecretString,
        slots: &Arc<Semaphore>,
        wait: Duration,
    ) -> AuthResult<User> {
        self.judge_with(name, password, Purpose::SignIn, slots, wait)
            .await
            .map_err(|denial| match denial {
                Denial::Refused { .. } | Denial::LockedOut { .. } => AuthError::InvalidCredentials,
                Denial::Backend(e) => e,
            })
    }

    /// Like [`AuthBackend::authenticate`], but a refusal says why. The reason
    /// is for the server's own log and metric only; the caller still answers
    /// every refusal alike (T68, V177).
    pub async fn judge(&self, name: &str, password: &SecretString) -> Result<User, Denial> {
        self.judge_with(
            name,
            password,
            Purpose::SignIn,
            &VERIFY_SLOTS,
            VERIFY_QUEUE_TIMEOUT,
        )
        .await
    }

    /// Check the password of an already signed-in user (the self
    /// change-password step). Unlike [`Self::judge`] it never touches the
    /// failed-login counter: a stolen bearer token must not be able to lock
    /// the real user out by guessing here (V577).
    pub async fn judge_recheck(&self, name: &str, password: &SecretString) -> Result<User, Denial> {
        self.judge_with(
            name,
            password,
            Purpose::Recheck,
            &VERIFY_SLOTS,
            VERIFY_QUEUE_TIMEOUT,
        )
        .await
    }

    async fn judge_with(
        &self,
        name: &str,
        password: &SecretString,
        purpose: Purpose,
        slots: &Arc<Semaphore>,
        wait: Duration,
    ) -> Result<User, Denial> {
        // V211: no account may hold an empty password, so refuse it before
        // any lookup or argon2, on every sign-in path (the Jellyfin and
        // native logins reach here through the throttle). The answer does
        // not depend on whether the name exists, and the throttle counts it
        // as a wrong password.
        if password.expose().is_empty() {
            metrics::counter!("pharos_login_empty_password_total").increment(1);
            // The typed name may be a pasted secret: log its length only, as
            // the other refusals do.
            tracing::warn!(
                name_len = name.chars().count(),
                reason = "empty_password",
                "sign-in refused"
            );
            return Err(Denial::Refused {
                reason: LoginFailure::BadPassword,
                name_mismatch: NameMismatch::None,
            });
        }
        let typed = name;
        let record = match self.account_named(typed).await.map_err(Denial::Backend)? {
            Ok(record) => record,
            Err(reason) => {
                self.dummy_verify(password, slots, wait)
                    .await
                    .map_err(Denial::Backend)?;
                return Err(Denial::Refused {
                    reason,
                    name_mismatch: NameMismatch::None,
                });
            }
        };
        let name_mismatch = NameMismatch::between(typed, &record.name);
        let matched = match self
            .verify_off_worker(record.password_hash.expose(), password, slots, wait)
            .await
            .map_err(Denial::Backend)?
        {
            Bounded::Busy => return Err(Denial::Backend(busy_refusal())),
            Bounded::Done(verdict) => verdict.map_err(Denial::Backend)?,
        };
        if !matched {
            // Jellyfin counts a wrong password only for an enabled user: a
            // disabled account is refused before the counter moves.
            if purpose == Purpose::SignIn
                && !record.policy.is_disabled
                && self.count_failed_login(&record).await
            {
                return Err(Denial::LockedOut {
                    user: record.id,
                    name_mismatch,
                });
            }
            return Err(Denial::Refused {
                reason: LoginFailure::BadPassword,
                name_mismatch,
            });
        }
        // T68 — a disabled user must not authenticate even with valid
        // credentials. Checked after the password verify so a disabled account
        // is indistinguishable from a wrong password (no account-state
        // enumeration): both yield InvalidCredentials → 401.
        if record.policy.is_disabled {
            return Err(Denial::Refused {
                reason: LoginFailure::Disabled,
                name_mismatch,
            });
        }
        // Jellyfin zeroes InvalidLoginAttemptCount on every successful login.
        if purpose == Purpose::SignIn {
            if let Err(e) = self.users.reset_failed_logins(record.id).await {
                tracing::error!(user.id = %record.id, error = %e, "auth: could not reset failed-login counter");
            }
        }
        Ok(record.into_user())
    }

    /// The account a typed sign-in name names: matched ignoring case and
    /// surrounding space, exact match first. `Err(UnknownUser)` when there is
    /// none, `Err(AmbiguousName)` when several accounts differ only by case
    /// and none is exactly what was typed. Every credential check that starts
    /// from a typed name asks here, so they all read a name alike.
    pub async fn account_named(&self, typed: &str) -> AuthResult<Result<UserRecord, LoginFailure>> {
        let name = typed.trim();
        let mut found = self.users.lookup_by_name_ignore_case(name).await?;
        // Matches arrive exact-first. Several accounts differing only by case
        // are ambiguous unless one is exactly what was typed.
        let ambiguous = found.len() > 1 && found.first().is_some_and(|r| r.name != name);
        if ambiguous {
            tracing::warn!(
                reason = LoginFailure::AmbiguousName.label(),
                name_len = name.chars().count(),
                "login refused: the name matches several accounts that differ only by case"
            );
            return Ok(Err(LoginFailure::AmbiguousName));
        }
        let first = found.drain(..).next();
        Ok(first.ok_or(LoginFailure::UnknownUser))
    }

    /// Whether `password` matches `hash`, checked on a blocking thread under
    /// the same slot bound as every sign-in. For credentials that are not the
    /// account password (an e-reader password's secret, ADR-0128); callers
    /// reach it only through [`LoginThrottle::verify_with`].
    pub async fn verify_secret(&self, hash: &str, password: &SecretString) -> AuthResult<bool> {
        match self
            .verify_off_worker(hash, password, &VERIFY_SLOTS, VERIFY_QUEUE_TIMEOUT)
            .await?
        {
            Bounded::Busy => Err(busy_refusal()),
            Bounded::Done(verdict) => verdict,
        }
    }

    /// One wasted verify, so a check that found nothing to verify against
    /// costs what a real one does (V177).
    pub async fn verify_nothing(&self, password: &SecretString) -> AuthResult<()> {
        self.dummy_verify(password, &VERIFY_SLOTS, VERIFY_QUEUE_TIMEOUT)
            .await
    }

    /// Jellyfin `UserManager.AuthenticateUser`: add one to the user's failed
    /// login count and, once it reaches `LoginAttemptsBeforeLockout`, disable
    /// the account (an admin re-enables it). A store error is logged, not
    /// returned: the password was wrong either way (V577). Returns whether
    /// this failure disabled the account, so the caller can announce it.
    async fn count_failed_login(&self, record: &UserRecord) -> bool {
        let count = match self.users.record_failed_login(record.id).await {
            Ok(n) => n,
            Err(e) => {
                tracing::error!(user.id = %record.id, error = %e, "auth: could not record failed login");
                return false;
            }
        };
        let Some(limit) = record.policy.lockout_threshold() else {
            return false;
        };
        if count < limit {
            return false;
        }
        match self.users.disable_user(record.id).await {
            Ok(()) => {
                metrics::counter!("pharos_login_lockout_total").increment(1);
                // An administrator is locked out like anyone else (V577:
                // sparing the last one would hand a guesser unlimited tries
                // at it). Say so, with the way back, in case none is left.
                let admin = record.policy.admin;
                tracing::warn!(
                    user.id = %record.id,
                    attempts = count,
                    limit,
                    admin,
                    recovery = if admin { RECOVERY_HINT } else { "" },
                    "user disabled after too many failed logins"
                );
                true
            }
            Err(e) => {
                tracing::error!(user.id = %record.id, error = %e, "auth: lockout could not disable the user");
                false
            }
        }
    }

    /// Re-enable the account named `name` (exact name) and zero its
    /// failed-login count in the same store write (V577). The host-side
    /// recovery when the lockout has disabled every administrator
    /// (`pharos admin enable-user --name …`): it writes the store directly,
    /// so it needs no one signed in. Returns whether the account was
    /// disabled before.
    pub async fn enable_user(&self, name: &str) -> AuthResult<EnableUserOutcome> {
        let record = self.users.lookup_by_name(name).await?;
        let mut was_disabled = false;
        self.users
            .update_policy(record.id, FailedLogins::Reset, |mut p, _| {
                was_disabled = p.is_disabled;
                p.is_disabled = false;
                Ok::<_, AuthError>(p)
            })
            .await?;
        tracing::warn!(
            user.id = %record.id,
            user.name = %record.name,
            was_disabled,
            admin = record.policy.admin,
            "user re-enabled from the host, failed-login count reset"
        );
        Ok(if was_disabled {
            EnableUserOutcome::Enabled
        } else {
            EnableUserOutcome::AlreadyEnabled
        })
    }

    /// Create a user with the given plaintext password, hashing it first.
    /// Idempotent: a name collision yields [`CreateUserOutcome::AlreadyExists`]
    /// rather than an error, so re-running a bootstrap command is safe.
    /// This is the supported way to bootstrap the first admin
    /// (`pharos admin create-user --name … --password … --admin`).
    pub async fn create_user(
        &self,
        name: &str,
        password: &SecretString,
        admin: bool,
    ) -> AuthResult<CreateUserOutcome> {
        // V211: no account has an empty password, whichever caller asks.
        if password.expose().is_empty() {
            tracing::warn!(user.name = %name, reason = "empty_password", "user create refused");
            return Err(AuthError::InvalidCredentials);
        }
        let hash = self.hash_password_off_worker(password).await?;
        let record = UserRecord {
            id: UserId::new(),
            name: name.to_string(),
            password_hash: hash,
            policy: UserPolicy {
                admin,
                ..Default::default()
            },
        };
        match self.users.create(record).await {
            Ok(()) => Ok(CreateUserOutcome::Created),
            Err(AuthError::Conflict) => Ok(CreateUserOutcome::AlreadyExists),
            Err(e) => Err(e),
        }
    }
}

impl<U: UserStore> AuthBackend for BuiltinAuth<U> {
    #[tracing::instrument(skip(self, password), fields(user.name = %name))]
    async fn authenticate(&self, name: &str, password: &SecretString) -> AuthResult<User> {
        self.authenticate_with(name, password, &VERIFY_SLOTS, VERIFY_QUEUE_TIMEOUT)
            .await
    }
}

/// Why a password attempt got no user. The label is a dashboard contract
/// (`pharos_login_failed_total{reason}`) and a log field; keep the strings
/// stable. It never reaches a response: every refusal answers alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginFailure {
    UnknownUser,
    BadPassword,
    Disabled,
    /// Refused by the throttle before any password check.
    Throttled,
    /// Several accounts match the typed name ignoring case, and none matches
    /// it exactly.
    AmbiguousName,
    /// The attempt was dropped before a verdict (the request was cancelled).
    Unjudged,
}

impl LoginFailure {
    pub const ALL: [Self; 6] = [
        Self::UnknownUser,
        Self::BadPassword,
        Self::Disabled,
        Self::Throttled,
        Self::AmbiguousName,
        Self::Unjudged,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::UnknownUser => "unknown_user",
            Self::BadPassword => "bad_password",
            Self::Disabled => "disabled",
            Self::Throttled => "throttled",
            Self::AmbiguousName => "ambiguous_name",
            Self::Unjudged => "unjudged",
        }
    }
}

/// How the typed name differs from the stored name of the account it found.
/// `None` also covers "no account found": there is nothing to compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameMismatch {
    None,
    Case,
    Whitespace,
    CaseAndWhitespace,
}

impl NameMismatch {
    pub fn between(typed: &str, stored: &str) -> Self {
        let trimmed = typed.trim();
        match (trimmed != typed, trimmed != stored) {
            (false, false) => Self::None,
            (false, true) => Self::Case,
            (true, false) => Self::Whitespace,
            (true, true) => Self::CaseAndWhitespace,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Case => "case",
            Self::Whitespace => "whitespace",
            Self::CaseAndWhitespace => "case_and_whitespace",
        }
    }
}

/// What a password check is for. Only a sign-in moves the failed-login
/// counter (V577).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    SignIn,
    Recheck,
}

/// Why [`BuiltinAuth::judge`] returned no user.
#[derive(Debug)]
pub enum Denial {
    Refused {
        reason: LoginFailure,
        name_mismatch: NameMismatch,
    },
    /// A wrong password that reached `LoginAttemptsBeforeLockout` and
    /// disabled the account. Answers like [`Denial::Refused`] with
    /// `BadPassword`; the caller announces the revocation (V577).
    LockedOut {
        user: UserId,
        name_mismatch: NameMismatch,
    },
    /// No verdict: the store failed or no verify slot freed in time.
    Backend(AuthError),
}

/// Which counter refused a login attempt. The label is a dashboard contract
/// (`pharos_login_throttled_total{reason}`); keep the strings stable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThrottleReason {
    User,
    Ip,
}

impl ThrottleReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Ip => "ip",
        }
    }
}

/// A refused login attempt: how long the caller must wait, and which counter
/// said so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryAfter {
    pub reason: ThrottleReason,
    /// Whole seconds, rounded up, never zero.
    pub secs: u64,
}

/// Why [`LoginThrottle::verify`] returned no user.
#[derive(Debug)]
pub enum LoginRefusal {
    /// Refused before any hash: answer 429 with `Retry-After`.
    Throttled(RetryAfter),
    /// Wrong password or no such user; counted against both keys.
    Invalid,
    /// Wrong password that disabled the account (V577). Answer it as
    /// [`LoginRefusal::Invalid`], and announce the user's revocation so open
    /// native sockets drop.
    LockedOut(UserId),
    /// The user store failed; not counted.
    Backend(AuthError),
}

/// Running failure counts after an attempt was admitted, for logging.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FailureCounts {
    pub user: u32,
    pub ip: u32,
}

/// Longest username kept as a key; anything longer is truncated so a hostile
/// client cannot make each entry arbitrarily large.
const MAX_KEY_CHARS: usize = 128;

/// Entries kept per table (usernames, addresses). Past this, expired entries
/// go first, then the stalest, so spraying distinct usernames cannot grow the
/// tables without bound.
const MAX_ENTRIES: usize = 10_000;

#[derive(Debug, Clone, Copy)]
struct Entry {
    failures: u32,
    last_failure: Instant,
}

/// Shared per-username and per-address login throttle (V174).
///
/// Every code path that verifies a password calls [`begin`](Self::begin)
/// before the (expensive) hash and settles the returned [`Attempt`] after it.
/// `begin` checks and reserves under one lock, counting the attempt as a
/// failure up front, so concurrent guesses cannot all pass the check while the
/// first hash is still running. Time is a parameter so tests are
/// deterministic. Accounts are never locked; a throttled key is told to retry
/// later and its delay doubles with each further failure. A success clears the
/// username's count but only takes back its own reservation on the address, so
/// an attacker with a valid account cannot reset the address's budget.
///
/// The per-address limit applies only when the server knows its proxies
/// ([`with_per_ip`](Self::with_per_ip)): behind an ingress that is not in
/// `trusted_proxies`, every client shares the ingress's address, and one
/// typo-prone TV would 429 the whole household.
#[derive(Debug)]
pub struct LoginThrottle {
    policy: LoginThrottleConfig,
    per_ip: bool,
    tables: Mutex<Tables>,
}

#[derive(Debug, Default)]
struct Tables {
    users: HashMap<String, Entry>,
    ips: HashMap<IpAddr, Entry>,
}

impl Default for LoginThrottle {
    fn default() -> Self {
        Self::new(LoginThrottleConfig::default())
    }
}

fn user_key(user: &str) -> String {
    user.chars()
        .take(MAX_KEY_CHARS)
        .flat_map(char::to_lowercase)
        .collect()
}

/// IPv6 clients usually hold a whole /64, so key on that prefix; otherwise one
/// host could rotate through 2^64 addresses to dodge the limit.
pub(crate) fn ip_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => {
            let mut o = v6.octets();
            o[8..].fill(0);
            IpAddr::V6(Ipv6Addr::from(o))
        }
    }
}

impl LoginThrottle {
    pub fn new(policy: LoginThrottleConfig) -> Self {
        Self {
            policy,
            per_ip: true,
            tables: Mutex::new(Tables::default()),
        }
    }

    /// Whether the per-address limit is enforced. Failures are still counted
    /// per address either way, so the "login failed" line keeps both counts.
    #[must_use]
    pub fn with_per_ip(mut self, per_ip: bool) -> Self {
        self.per_ip = per_ip;
        self
    }

    pub fn per_ip(&self) -> bool {
        self.per_ip
    }

    /// Logs and publishes `pharos_login_throttle_per_ip_active` (0 or 1);
    /// call once at startup. Inactive is a WARN naming why, so an operator
    /// finds it by query rather than by a household's failed logins.
    pub fn record_state(&self) {
        metrics::gauge!("pharos_login_throttle_per_ip_active")
            .set(f64::from(u8::from(self.per_ip)));
        if self.per_ip {
            tracing::info!(
                max_failures_per_user = self.policy.max_failures_per_user,
                max_failures_per_ip = self.policy.max_failures_per_ip,
                "login throttle: per-user and per-address limits active"
            );
        } else {
            tracing::warn!(
                max_failures_per_user = self.policy.max_failures_per_user,
                reason = "trusted_proxies is empty",
                "login throttle: per-address limit INACTIVE; only the per-user limit applies. \
                 Set [server].trusted_proxies to the ingress CIDR to enable it"
            );
        }
    }

    fn window(&self) -> Duration {
        Duration::from_secs(self.policy.window_secs)
    }

    /// Seconds a key with `failures` failures must wait after its last one;
    /// zero below the threshold.
    fn delay(&self, failures: u32, threshold: u32) -> Duration {
        if failures < threshold.max(1) {
            return Duration::ZERO;
        }
        // 1 s at the threshold, doubling per further failure; the exponent is
        // clamped so the shift cannot overflow before the cap applies.
        let exp = (failures - threshold.max(1)).min(20);
        Duration::from_secs((1_u64 << exp).min(self.policy.max_backoff_secs))
    }

    fn remaining(&self, e: Option<&Entry>, threshold: u32, now: Instant) -> Duration {
        let Some(e) = e else {
            return Duration::ZERO;
        };
        let since = now.saturating_duration_since(e.last_failure);
        if since >= self.window() {
            return Duration::ZERO;
        }
        self.delay(e.failures, threshold).saturating_sub(since)
    }

    /// Admit or refuse one password attempt for `user` from `ip`, atomically.
    ///
    /// Refused: returns how long to wait, records
    /// `pharos_login_throttled_total{reason}` and WARNs with the reason,
    /// username, address and wait. Admitted: the attempt is counted as a
    /// failure immediately; call [`Attempt::succeeded`] if the password was
    /// right, or [`Attempt::abandon`] if it was never judged (backend error).
    /// Dropping the attempt otherwise leaves it counted and logs
    /// "login failed" with both running counts.
    ///
    /// Private: callers go through [`verify`](Self::verify) or [`verify_with`](Self::verify_with), so no path can
    /// check a password without the throttle (V174).
    fn begin(&self, user: &str, ip: IpAddr, now: Instant) -> Result<Attempt<'_>, RetryAfter> {
        let uk = user_key(user);
        let ik = ip_key(ip);
        let window = self.window();
        let admitted = {
            let mut t = self.lock();
            let by_user = self.remaining(t.users.get(&uk), self.policy.max_failures_per_user, now);
            let by_ip = if self.per_ip {
                self.remaining(t.ips.get(&ik), self.policy.max_failures_per_ip, now)
            } else {
                Duration::ZERO
            };
            let (reason, wait) = if by_ip > by_user {
                (ThrottleReason::Ip, by_ip)
            } else {
                (ThrottleReason::User, by_user)
            };
            if wait.is_zero() {
                let user = bump(
                    &mut t.users,
                    uk.clone(),
                    now,
                    window,
                    self.policy.max_failures_per_user,
                );
                let ip = bump(&mut t.ips, ik, now, window, self.policy.max_failures_per_ip);
                Ok(FailureCounts { user, ip })
            } else {
                Err((reason, wait))
            }
        };
        match admitted {
            Ok(counts) => Ok(Attempt {
                throttle: self,
                user_key: uk,
                ip_key: ik,
                client_ip: ip,
                counts,
                name_len: user.chars().count(),
                failure: None,
                settled: false,
            }),
            Err((reason, wait)) => {
                let secs = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
                metrics::counter!("pharos_login_throttled_total", "reason" => reason.label())
                    .increment(1);
                metrics::counter!("pharos_login_failed_total", "reason" => LoginFailure::Throttled.label())
                    .increment(1);
                tracing::warn!(
                    reason = reason.label(),
                    user = %uk,
                    client_ip = %ip,
                    retry_after_secs = secs,
                    "login throttled: too many failed attempts"
                );
                Err(RetryAfter { reason, secs })
            }
        }
    }

    /// The one way to check a password (V174): admit the attempt, verify it
    /// with `auth`, and settle it. A wrong password or unknown user stays
    /// counted; a store failure is given back, because the password was never
    /// judged.
    pub async fn verify<U: UserStore>(
        &self,
        auth: &BuiltinAuth<U>,
        user: &str,
        password: &SecretString,
        ip: IpAddr,
    ) -> Result<User, LoginRefusal> {
        self.verify_for(auth, user, password, ip, Purpose::SignIn)
            .await
    }

    /// Like [`Self::verify`] for the signed-in user's own password check
    /// (change password): throttled the same way, but a wrong password does
    /// not count toward `LoginAttemptsBeforeLockout`, so a stolen bearer
    /// token cannot lock the owner out (V577). Jellyfin's
    /// `UserController.UpdateUserPassword` calls `AuthenticateUser`, which
    /// does count here; pharos deliberately does not.
    pub async fn verify_recheck<U: UserStore>(
        &self,
        auth: &BuiltinAuth<U>,
        user: &str,
        password: &SecretString,
        ip: IpAddr,
    ) -> Result<User, LoginRefusal> {
        self.verify_for(auth, user, password, ip, Purpose::Recheck)
            .await
    }

    async fn verify_for<U: UserStore>(
        &self,
        auth: &BuiltinAuth<U>,
        user: &str,
        password: &SecretString,
        ip: IpAddr,
        purpose: Purpose,
    ) -> Result<User, LoginRefusal> {
        self.verify_with(user, ip, async {
            match purpose {
                Purpose::SignIn => auth.judge(user, password).await,
                Purpose::Recheck => auth.judge_recheck(user, password).await,
            }
        })
        .await
    }

    /// Admit one attempt for `user` from `ip`, run `judge`, and settle the
    /// attempt by its verdict, as [`Self::verify`] does for the account
    /// password. For a credential that is not the account password (an
    /// e-reader password, ADR-0128), which brings its own judge; the judge is
    /// not run at all when the attempt is throttled.
    pub async fn verify_with<T>(
        &self,
        user: &str,
        ip: IpAddr,
        judge: impl std::future::Future<Output = Result<T, Denial>>,
    ) -> Result<T, LoginRefusal> {
        let attempt = self
            .begin(user, ip, Instant::now())
            .map_err(LoginRefusal::Throttled)?;
        match judge.await {
            Ok(u) => {
                attempt.succeeded();
                Ok(u)
            }
            Err(Denial::Refused {
                reason,
                name_mismatch,
            }) => {
                // Dropped unsettled: stays counted as a failed login.
                attempt.fail(reason, name_mismatch);
                Err(LoginRefusal::Invalid)
            }
            Err(Denial::LockedOut {
                user: id,
                name_mismatch,
            }) => {
                attempt.fail(LoginFailure::BadPassword, name_mismatch);
                Err(LoginRefusal::LockedOut(id))
            }
            Err(Denial::Backend(e)) => {
                attempt.abandon();
                Err(LoginRefusal::Backend(e))
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Tables> {
        // A panic while holding the lock leaves only counters behind; they
        // are still safe to use.
        self.tables
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[cfg(test)]
    fn sizes(&self) -> (usize, usize) {
        let t = self.lock();
        (t.users.len(), t.ips.len())
    }
}

/// Take back one counted failure, forgetting the key once it reaches zero.
fn release<K: std::hash::Hash + Eq>(table: &mut HashMap<K, Entry>, key: &K) {
    if let Some(e) = table.get_mut(key) {
        e.failures = e.failures.saturating_sub(1);
        if e.failures == 0 {
            table.remove(key);
        }
    }
}

/// One admitted password attempt, counted as a failure until settled.
#[derive(Debug)]
#[must_use = "an unsettled attempt stays counted as a failed login"]
pub struct Attempt<'a> {
    throttle: &'a LoginThrottle,
    user_key: String,
    ip_key: IpAddr,
    client_ip: IpAddr,
    counts: FailureCounts,
    /// Characters the client typed, for the "login failed" log (never the name).
    name_len: usize,
    failure: Option<(LoginFailure, NameMismatch)>,
    settled: bool,
}

impl Attempt<'_> {
    /// The password was judged and refused: leave it counted and say why in
    /// the "login failed" log and `pharos_login_failed_total{reason}`.
    pub fn fail(mut self, reason: LoginFailure, name_mismatch: NameMismatch) {
        self.failure = Some((reason, name_mismatch));
    }

    /// Running counts including this attempt.
    pub fn counts(&self) -> FailureCounts {
        self.counts
    }

    /// The password was right: clear the username's failures and give back
    /// this attempt's own count on the address (earlier failures from the
    /// address stay, so a valid account cannot launder guesses at others).
    pub fn succeeded(mut self) {
        self.settled = true;
        let mut t = self.throttle.lock();
        t.users.remove(&self.user_key);
        release(&mut t.ips, &self.ip_key);
    }

    /// The password was never judged (e.g. the user store failed): take the
    /// reservation back instead of counting a failure.
    pub fn abandon(mut self) {
        self.settled = true;
        let mut t = self.throttle.lock();
        release(&mut t.users, &self.user_key);
        release(&mut t.ips, &self.ip_key);
    }
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        if !self.settled {
            let (reason, name_mismatch) = self
                .failure
                .unwrap_or((LoginFailure::Unjudged, NameMismatch::None));
            metrics::counter!("pharos_login_failed_total", "reason" => reason.label()).increment(1);
            tracing::info!(
                user = %self.user_key,
                name_len = self.name_len,
                reason = reason.label(),
                name_mismatch = name_mismatch.label(),
                client_ip = %self.client_ip,
                user_failures = self.counts.user,
                ip_failures = self.counts.ip,
                "login failed"
            );
        }
    }
}

fn bump<K: std::hash::Hash + Eq + Clone>(
    table: &mut HashMap<K, Entry>,
    key: K,
    now: Instant,
    window: Duration,
    threshold: u32,
) -> u32 {
    if table.len() >= MAX_ENTRIES && !table.contains_key(&key) {
        table.retain(|_, e| now.saturating_duration_since(e.last_failure) < window);
        if table.len() >= MAX_ENTRIES {
            // Evict the stalest key still below the threshold. A throttled
            // key goes only when every key is throttled, so spraying fresh
            // usernames cannot cheaply reset a victim's held counter: the
            // attacker would first have to drive 10 000 keys past the
            // threshold themselves.
            let stalest = table
                .iter()
                .min_by_key(|(_, e)| (e.failures >= threshold.max(1), e.last_failure))
                .map(|(k, _)| k.clone());
            if let Some(k) = stalest {
                table.remove(&k);
            }
        }
    }
    let e = table.entry(key).or_insert(Entry {
        failures: 0,
        last_failure: now,
    });
    if now.saturating_duration_since(e.last_failure) >= window {
        e.failures = 0;
    }
    e.failures = e.failures.saturating_add(1);
    e.last_failure = now;
    e.failures
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use pharos_core::{UserId, UserPolicy, UserRecord};
    use std::collections::HashMap;
    use tokio::sync::Mutex;

    #[derive(Default)]
    struct MemUsers {
        by_name: Mutex<HashMap<String, UserRecord>>,
        failed: Mutex<HashMap<UserId, i32>>,
    }

    fn mem_census(g: &HashMap<String, UserRecord>, id: UserId) -> pharos_core::AdminCensus {
        pharos_core::AdminCensus {
            other_enabled_admins: g
                .values()
                .filter(|r| r.id != id && r.policy.is_enabled_admin())
                .count(),
        }
    }

    impl UserStore for MemUsers {
        async fn create(&self, record: UserRecord) -> AuthResult<()> {
            let mut g = self.by_name.lock().await;
            if g.contains_key(&record.name) {
                return Err(AuthError::Conflict);
            }
            g.insert(record.name.clone(), record);
            Ok(())
        }
        async fn lookup_by_name(&self, name: &str) -> AuthResult<UserRecord> {
            self.by_name
                .lock()
                .await
                .get(name)
                .cloned()
                .ok_or(AuthError::UserNotFound)
        }
        async fn lookup_by_name_ignore_case(&self, name: &str) -> AuthResult<Vec<UserRecord>> {
            let want = name.to_lowercase();
            let mut found: Vec<UserRecord> = self
                .by_name
                .lock()
                .await
                .values()
                .filter(|r| r.name.to_lowercase() == want)
                .cloned()
                .collect();
            found.sort_by_key(|r| (r.name != name, r.name.clone()));
            Ok(found)
        }
        async fn get(&self, id: UserId) -> AuthResult<UserRecord> {
            self.by_name
                .lock()
                .await
                .values()
                .find(|r| r.id == id)
                .cloned()
                .ok_or(AuthError::UserNotFound)
        }
        async fn list(&self) -> AuthResult<Vec<UserRecord>> {
            let g = self.by_name.lock().await;
            let mut v: Vec<UserRecord> = g.values().cloned().collect();
            v.sort_by_key(|a| a.name.to_lowercase());
            Ok(v)
        }
        async fn delete(&self, id: UserId) -> AuthResult<()> {
            let mut g = self.by_name.lock().await;
            let Some(key) = g.iter().find(|(_, r)| r.id == id).map(|(k, _)| k.clone()) else {
                return Err(AuthError::UserNotFound);
            };
            g.remove(&key);
            Ok(())
        }
        async fn set_policy(&self, id: UserId, policy: UserPolicy) -> AuthResult<()> {
            let mut g = self.by_name.lock().await;
            for rec in g.values_mut() {
                if rec.id == id {
                    rec.policy = policy;
                    return Ok(());
                }
            }
            Err(AuthError::UserNotFound)
        }
        async fn update_policy<F, E>(
            &self,
            id: UserId,
            logins: pharos_core::FailedLogins,
            patch: F,
        ) -> Result<UserPolicy, E>
        where
            F: FnOnce(UserPolicy, pharos_core::AdminCensus) -> Result<UserPolicy, E> + Send,
            E: From<AuthError> + Send,
        {
            let mut g = self.by_name.lock().await;
            let census = mem_census(&g, id);
            let rec = g
                .values_mut()
                .find(|r| r.id == id)
                .ok_or(AuthError::UserNotFound)?;
            rec.policy = patch(rec.policy.clone(), census)?;
            let policy = rec.policy.clone();
            drop(g);
            if logins == pharos_core::FailedLogins::Reset {
                self.failed.lock().await.remove(&id);
            }
            Ok(policy)
        }
        async fn delete_checked<F, E>(&self, id: UserId, check: F) -> Result<(), E>
        where
            F: FnOnce(&UserPolicy, pharos_core::AdminCensus) -> Result<(), E> + Send,
            E: From<AuthError> + Send,
        {
            let mut g = self.by_name.lock().await;
            let census = mem_census(&g, id);
            let Some((key, rec)) = g.iter().find(|(_, r)| r.id == id) else {
                return Err(AuthError::UserNotFound.into());
            };
            check(&rec.policy, census)?;
            let key = key.clone();
            g.remove(&key);
            Ok(())
        }
        async fn set_password(&self, id: UserId, password_hash: SecretString) -> AuthResult<()> {
            let mut g = self.by_name.lock().await;
            for rec in g.values_mut() {
                if rec.id == id {
                    rec.password_hash = password_hash;
                    return Ok(());
                }
            }
            Err(AuthError::UserNotFound)
        }
        async fn record_failed_login(&self, id: UserId) -> AuthResult<i32> {
            let mut g = self.failed.lock().await;
            let n = g.entry(id).or_insert(0);
            *n += 1;
            Ok(*n)
        }
        async fn reset_failed_logins(&self, id: UserId) -> AuthResult<()> {
            self.failed.lock().await.remove(&id);
            Ok(())
        }
        async fn disable_user(&self, id: UserId) -> AuthResult<()> {
            let mut g = self.by_name.lock().await;
            for rec in g.values_mut() {
                if rec.id == id {
                    rec.policy.is_disabled = true;
                    return Ok(());
                }
            }
            Err(AuthError::UserNotFound)
        }
    }

    async fn fresh() -> BuiltinAuth<MemUsers> {
        BuiltinAuth::new(MemUsers::default())
    }

    async fn seed(auth: &BuiltinAuth<MemUsers>, name: &str, pw: &str) -> UserRecord {
        let hash = auth.hash_password(&SecretString::new(pw)).unwrap();
        let rec = UserRecord {
            id: UserId::new(),
            name: name.into(),
            password_hash: hash,
            policy: UserPolicy::default(),
        };
        auth.users().create(rec.clone()).await.unwrap();
        rec
    }

    #[tokio::test]
    async fn authenticate_happy_path() {
        let auth = fresh().await;
        let rec = seed(&auth, "ali", "hunter2").await;
        let user = auth
            .authenticate("ali", &SecretString::new("hunter2"))
            .await
            .unwrap();
        assert_eq!(user.id, rec.id);
        assert_eq!(user.name, "ali");
    }

    #[tokio::test]
    async fn wrong_password_is_invalid_credentials() {
        let auth = fresh().await;
        seed(&auth, "ali", "hunter2").await;
        match auth.authenticate("ali", &SecretString::new("wrong")).await {
            Err(AuthError::InvalidCredentials) => {}
            other => panic!("expected InvalidCredentials, got {other:?}"),
        }
    }

    // V211 — the stored hash is hash(""), so only the empty-password check
    // stands between this account and a sign-in.
    #[tokio::test]
    async fn empty_password_is_refused_even_when_the_stored_hash_is_for_empty() {
        let auth = fresh().await;
        seed(&auth, "ali", "").await;
        match auth.authenticate("ali", &SecretString::new("")).await {
            Err(AuthError::InvalidCredentials) => {}
            other => panic!("expected InvalidCredentials, got {other:?}"),
        }
    }

    // V211 — the Jellyfin and native logins go through the throttle, which
    // judges rather than authenticates; an empty password is refused there too.
    #[tokio::test]
    async fn the_throttled_sign_in_path_refuses_an_empty_password() {
        let auth = fresh().await;
        seed(&auth, "ali", "").await;
        match auth.judge("ali", &SecretString::new("")).await {
            Err(Denial::Refused { .. }) => {}
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn create_user_refuses_an_empty_password() {
        let auth = fresh().await;
        assert!(matches!(
            auth.create_user("ali", &SecretString::new(""), false).await,
            Err(AuthError::InvalidCredentials)
        ));
        assert!(auth.users().lookup_by_name("ali").await.is_err());
    }

    #[tokio::test]
    async fn empty_password_refusal_is_counted_and_skips_argon2() {
        let rec = metrics_util::debugging::DebuggingRecorder::new();
        let _m = metrics::set_default_local_recorder(&rec);
        let auth = fresh().await;
        seed(&auth, "ali", "").await;
        let _ = auth.authenticate("ali", &SecretString::new("")).await;
        let _ = auth.authenticate("nobody", &SecretString::new("")).await;
        // One snapshot for both counters, so reading the first cannot hide
        // the second.
        let counters = counters(&rec);
        let read = |name: &str| counters.get(name).copied().unwrap_or(0);
        assert_eq!(
            read("pharos_login_empty_password_total"),
            2,
            "each empty-password sign-in must be counted"
        );
        assert_eq!(
            read("pharos_auth_dummy_verify_total"),
            0,
            "an empty password is refused before any argon2 work"
        );
    }

    fn counter_value(rec: &metrics_util::debugging::DebuggingRecorder, name: &str) -> u64 {
        use metrics_util::debugging::DebugValue;
        rec.snapshotter()
            .snapshot()
            .into_vec()
            .into_iter()
            .find_map(|(key, _, _, v)| match v {
                DebugValue::Counter(n) if key.key().name() == name => Some(n),
                _ => None,
            })
            .unwrap_or(0)
    }

    /// Every counter in one snapshot of `rec`, by name.
    fn counters(
        rec: &metrics_util::debugging::DebuggingRecorder,
    ) -> std::collections::HashMap<String, u64> {
        use metrics_util::debugging::DebugValue;
        rec.snapshotter()
            .snapshot()
            .into_vec()
            .into_iter()
            .filter_map(|(key, _, _, v)| match v {
                DebugValue::Counter(n) => Some((key.key().name().to_owned(), n)),
                _ => None,
            })
            .collect()
    }

    fn dummy_verify_count(rec: &metrics_util::debugging::DebuggingRecorder) -> u64 {
        counter_value(rec, "pharos_auth_dummy_verify_total")
    }

    fn wrong() -> SecretString {
        SecretString::new("wrong")
    }

    async fn seed_with_limit(auth: &BuiltinAuth<MemUsers>, limit: i32) -> UserRecord {
        let mut rec = seed(auth, "ali", "hunter2").await;
        rec.policy.login_attempts_before_lockout = limit;
        auth.users()
            .set_policy(rec.id, rec.policy.clone())
            .await
            .unwrap();
        rec
    }

    /// V577: the limit-th wrong password disables the account, reports the
    /// lockout to the caller (who announces it), and counts it.
    #[tokio::test]
    async fn the_wrong_password_that_reaches_the_limit_reports_a_lockout() {
        let rec = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&rec);
        let _m = metrics::set_default_local_recorder(&rec);
        let auth = fresh().await;
        let user = seed_with_limit(&auth, 2).await;

        assert!(matches!(
            auth.judge("ali", &wrong()).await,
            Err(Denial::Refused { .. })
        ));
        match auth.judge("ali", &wrong()).await {
            Err(Denial::LockedOut { user: id, .. }) => assert_eq!(id, user.id),
            other => panic!("expected a lockout, got {other:?}"),
        }
        assert!(auth.users().get(user.id).await.unwrap().policy.is_disabled);
        let counted = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find(|(k, ..)| k.key().name() == "pharos_login_lockout_total");
        assert!(
            matches!(
                counted,
                Some((.., metrics_util::debugging::DebugValue::Counter(1)))
            ),
            "{counted:?}"
        );
    }

    /// V577 (B1590 review): the lockout disables an administrator too, the
    /// last one included, and `enable_user` (the `pharos admin enable-user`
    /// recovery) brings the account back with a clean count, so one typo
    /// after recovery does not lock it again; a missing name is an error.
    /// Disarm check: an `enable_user` that keeps the count leaves the next
    /// wrong password locking the account at once.
    #[tokio::test]
    async fn the_host_can_re_enable_a_locked_out_last_admin_with_a_clean_count() {
        let auth = fresh().await;
        let user = seed_with_limit(&auth, 2).await;
        auth.users()
            .update_policy(user.id, FailedLogins::Keep, |p, _| {
                Ok::<_, AuthError>(UserPolicy { admin: true, ..p })
            })
            .await
            .unwrap();
        let _ = auth.judge("ali", &wrong()).await;
        assert!(matches!(
            auth.judge("ali", &wrong()).await,
            Err(Denial::LockedOut { .. })
        ));
        assert!(auth.users().get(user.id).await.unwrap().policy.is_disabled);

        assert_eq!(
            auth.enable_user("ali").await.unwrap(),
            EnableUserOutcome::Enabled
        );
        let back = auth.users().get(user.id).await.unwrap().policy;
        assert!(!back.is_disabled && back.admin, "{back:?}");
        assert!(
            matches!(
                auth.judge("ali", &wrong()).await,
                Err(Denial::Refused { .. })
            ),
            "the count started clean"
        );
        assert_eq!(
            auth.enable_user("ali").await.unwrap(),
            EnableUserOutcome::AlreadyEnabled
        );
        assert!(matches!(
            auth.enable_user("nobody").await,
            Err(AuthError::UserNotFound)
        ));
    }

    /// V577: the change-password check never moves the counter, so a stolen
    /// bearer token cannot lock the owner out by guessing the current password.
    #[tokio::test]
    async fn rechecking_a_password_never_counts_toward_lockout() {
        let auth = fresh().await;
        let user = seed_with_limit(&auth, 2).await;
        for _ in 0..6 {
            assert!(matches!(
                auth.judge_recheck("ali", &wrong()).await,
                Err(Denial::Refused { .. })
            ));
        }
        assert!(!auth.users().get(user.id).await.unwrap().policy.is_disabled);
        assert!(auth
            .judge_recheck("ali", &SecretString::new("hunter2"))
            .await
            .is_ok());
        // The two misses a sign-in may still make were not spent.
        assert!(matches!(
            auth.judge("ali", &wrong()).await,
            Err(Denial::Refused { .. })
        ));
    }

    /// The recheck also leaves a counted sign-in miss alone on success.
    #[tokio::test]
    async fn a_correct_recheck_does_not_reset_the_sign_in_count() {
        let auth = fresh().await;
        seed_with_limit(&auth, 2).await;
        assert!(matches!(
            auth.judge("ali", &wrong()).await,
            Err(Denial::Refused { .. })
        ));
        auth.judge_recheck("ali", &SecretString::new("hunter2"))
            .await
            .unwrap();
        assert!(matches!(
            auth.judge("ali", &wrong()).await,
            Err(Denial::LockedOut { .. })
        ));
    }

    /// Refused with no slot free, a login is a backend fault, never a wrong
    /// password: the throttle abandons the attempt instead of counting it.
    #[tokio::test]
    async fn busy_verify_is_a_backend_refusal_not_invalid_credentials() {
        let rec = metrics_util::debugging::DebuggingRecorder::new();
        let _m = metrics::set_default_local_recorder(&rec);
        let auth = fresh().await;
        seed(&auth, "ali", "hunter2").await;
        let no_slots = Arc::new(Semaphore::new(0));
        let wait = Duration::from_millis(50);

        match auth
            .authenticate_with("ali", &SecretString::new("hunter2"), &no_slots, wait)
            .await
        {
            Err(AuthError::Backend(msg)) => assert_eq!(msg, "password check busy"),
            other => panic!("known user: expected busy Backend, got {other:?}"),
        }
        match auth
            .authenticate_with("nobody", &wrong(), &no_slots, wait)
            .await
        {
            Err(AuthError::Backend(msg)) => assert_eq!(msg, "password check busy"),
            other => panic!("unknown user: expected busy Backend, got {other:?}"),
        }
        assert_eq!(counter_value(&rec, "pharos_password_verify_busy_total"), 2);
        assert_eq!(
            dummy_verify_count(&rec),
            0,
            "a refused unknown-user login burned no verify"
        );
    }

    /// Jellyfin matches the user name without regard to case or surrounding
    /// whitespace; a phone keyboard capitalises and pads the name.
    #[tokio::test]
    async fn login_matches_the_name_ignoring_case_and_surrounding_whitespace() {
        let auth = fresh().await;
        seed(&auth, "ali", "hunter2").await;
        let pw = SecretString::new("hunter2");
        for typed in ["Ali", "ALI", " ali", "ali\t", "  Ali "] {
            let user = auth.judge(typed, &pw).await.unwrap_or_else(|d| {
                panic!("{typed:?} should sign in: {d:?}");
            });
            assert_eq!(user.name, "ali", "{typed:?}");
        }
        assert!(matches!(
            auth.judge("Ali", &wrong()).await,
            Err(Denial::Refused {
                reason: LoginFailure::BadPassword,
                name_mismatch: NameMismatch::Case
            })
        ));
        assert!(matches!(
            auth.judge(" ALI", &wrong()).await,
            Err(Denial::Refused {
                name_mismatch: NameMismatch::CaseAndWhitespace,
                ..
            })
        ));
    }

    /// Two accounts that differ only by case: a name that is neither exactly
    /// is refused rather than guessed, and the refusal still pays a verify.
    /// An exact match still wins, so nobody who could sign in before is
    /// locked out.
    #[tokio::test]
    async fn names_differing_only_by_case_are_ambiguous_unless_typed_exactly() {
        let rec = metrics_util::debugging::DebuggingRecorder::new();
        let _m = metrics::set_default_local_recorder(&rec);
        let buf = LogBuf::default();
        let sub = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .finish();
        let _g = tracing::subscriber::set_default(sub);
        let auth = fresh().await;
        seed(&auth, "Sam", "pw-upper").await;
        seed(&auth, "sam", "pw-lower").await;

        match auth.judge("SAM", &SecretString::new("pw-upper")).await {
            Err(Denial::Refused {
                reason: LoginFailure::AmbiguousName,
                ..
            }) => {}
            other => panic!("expected ambiguous_name, got {other:?}"),
        }
        assert_eq!(
            dummy_verify_count(&rec),
            1,
            "ambiguous refusal burns a verify"
        );
        let log = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let warn = log
            .lines()
            .find(|l| l.contains("ambiguous_name"))
            .unwrap_or_else(|| panic!("no WARN in {log}"));
        assert!(
            warn.contains("WARN") && warn.contains("name_len=3"),
            "{warn}"
        );
        assert!(!log.contains("SAM"), "typed name echoed: {log}");

        assert_eq!(
            auth.judge("Sam", &SecretString::new("pw-upper"))
                .await
                .unwrap()
                .name,
            "Sam"
        );
        assert_eq!(
            auth.judge("sam", &SecretString::new("pw-lower"))
                .await
                .unwrap()
                .name,
            "sam"
        );
        // The exact match wins even when the other account's password is typed.
        assert!(auth
            .judge("sam", &SecretString::new("pw-upper"))
            .await
            .is_err());
    }

    #[derive(Clone, Default)]
    struct LogBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for LogBuf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
        type Writer = LogBuf;
        fn make_writer(&'a self) -> LogBuf {
            self.clone()
        }
    }

    /// V177 — every refusal pays an argon2 verify through the shared slots
    /// before it answers. With no slot free each one is a busy backend fault,
    /// not an `InvalidCredentials` that came back without verifying.
    #[tokio::test]
    async fn every_refusal_path_waits_for_a_verify_slot() {
        let auth = fresh().await;
        seed(&auth, "ali", "hunter2").await;
        let off = seed(&auth, "off", "hunter2").await;
        auth.users()
            .set_policy(
                off.id,
                UserPolicy {
                    is_disabled: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        seed(&auth, "Sam", "hunter2").await;
        seed(&auth, "sam", "hunter2").await;
        let no_slots = Arc::new(Semaphore::new(0));
        let wait = Duration::from_millis(20);

        for (case, name, password) in [
            ("ambiguous name", "SAM", "hunter2"),
            ("unknown user", "nobody", "hunter2"),
            ("wrong password", "ali", "wrong"),
            ("disabled user", "off", "hunter2"),
        ] {
            match auth
                .judge_with(
                    name,
                    &SecretString::new(password),
                    Purpose::SignIn,
                    &no_slots,
                    wait,
                )
                .await
            {
                Err(Denial::Backend(AuthError::Backend(msg))) => {
                    assert_eq!(msg, "password check busy", "{case}");
                }
                other => panic!("{case}: refused without waiting for a slot: {other:?}"),
            }
        }
    }

    /// The slot is handed back when the verify finishes, so one slot serves
    /// logins in turn, and the blocking path still accepts and refuses correctly.
    #[tokio::test]
    async fn one_slot_serves_logins_in_turn_and_is_released() {
        let auth = fresh().await;
        seed(&auth, "ali", "hunter2").await;
        let one = Arc::new(Semaphore::new(1));
        let wait = Duration::from_secs(5);

        assert!(auth
            .authenticate_with("ali", &SecretString::new("hunter2"), &one, wait)
            .await
            .is_ok());
        assert!(matches!(
            auth.authenticate_with("ali", &wrong(), &one, wait).await,
            Err(AuthError::InvalidCredentials)
        ));
        assert!(auth
            .authenticate_with("ali", &SecretString::new("hunter2"), &one, wait)
            .await
            .is_ok());
        assert_eq!(one.available_permits(), 1);
    }

    /// Hashing draws on the same slots as verifying: with none free it is
    /// refused as busy, counted, and no hash is computed.
    #[tokio::test]
    async fn busy_hash_is_a_backend_refusal_and_is_counted() {
        let rec = metrics_util::debugging::DebuggingRecorder::new();
        let _m = metrics::set_default_local_recorder(&rec);
        let auth = fresh().await;
        let no_slots = Arc::new(Semaphore::new(0));

        match auth
            .hash_password_with(
                &SecretString::new("hunter2"),
                &no_slots,
                Duration::from_millis(50),
            )
            .await
        {
            Err(AuthError::Backend(msg)) => assert_eq!(msg, "password check busy"),
            other => panic!("expected busy Backend, got {other:?}"),
        }
        assert_eq!(counter_value(&rec, "pharos_password_verify_busy_total"), 1);
    }

    /// With slots free the async hash returns a real argon2 hash that verifies,
    /// and gives its slot back.
    #[tokio::test]
    async fn hash_off_worker_returns_a_hash_that_verifies_and_releases_its_slot() {
        let auth = fresh().await;
        let one = Arc::new(Semaphore::new(1));

        let hash = auth
            .hash_password_with(&SecretString::new("hunter2"), &one, Duration::from_secs(5))
            .await
            .unwrap();
        let parsed = PasswordHash::new(hash.expose()).unwrap();
        assert!(auth.argon.verify_password(b"hunter2", &parsed).is_ok());
        assert!(auth.argon.verify_password(b"wrong", &parsed).is_err());
        assert_eq!(one.available_permits(), 1);
    }

    /// The fallback costs what a real hash costs: same algorithm and
    /// parameters as `Argon2::default()`, and it parses.
    #[test]
    fn the_fallback_dummy_hash_matches_the_default_parameters() {
        let fallback = PasswordHash::new(FALLBACK_DUMMY_HASH).unwrap();
        let fresh = Argon2::default().hash_password(DUMMY_PASSWORD).unwrap();
        assert_eq!(fallback.algorithm, fresh.algorithm);
        assert_eq!(fallback.version, fresh.version);
        assert_eq!(fallback.params.to_string(), fresh.params.to_string());
        assert!(Argon2::default()
            .verify_password(DUMMY_PASSWORD, &fallback)
            .is_ok());
    }

    // V177 — an unknown user costs the same argon2 work as a known one.
    #[tokio::test]
    async fn unknown_user_pays_a_dummy_verify_known_user_does_not() {
        let rec = metrics_util::debugging::DebuggingRecorder::new();
        let _m = metrics::set_default_local_recorder(&rec);
        let auth = fresh().await;
        seed(&auth, "ali", "hunter2").await;

        let _ = auth.authenticate("ali", &SecretString::new("wrong")).await;
        let _ = auth
            .authenticate("ali", &SecretString::new("hunter2"))
            .await;
        assert_eq!(
            dummy_verify_count(&rec),
            0,
            "known user is verified for real"
        );

        match auth.authenticate("nobody", &SecretString::new("x")).await {
            Err(AuthError::InvalidCredentials) => {}
            other => panic!("expected InvalidCredentials, got {other:?}"),
        }
        assert_eq!(
            dummy_verify_count(&rec),
            1,
            "unknown user must burn a verify"
        );
    }

    #[tokio::test]
    async fn unknown_user_is_invalid_credentials_not_user_not_found() {
        // V8 spirit: do not leak existence of accounts via differing errors.
        let auth = fresh().await;
        match auth.authenticate("nope", &SecretString::new("x")).await {
            Err(AuthError::InvalidCredentials) => {}
            other => panic!("expected InvalidCredentials, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn hash_is_not_plaintext() {
        let auth = fresh().await;
        let h = auth.hash_password(&SecretString::new("hunter2")).unwrap();
        assert!(h.expose().starts_with("$argon2"));
        assert!(!h.expose().contains("hunter2"));
    }

    #[tokio::test]
    async fn create_user_creates_admin_that_can_authenticate() {
        let auth = fresh().await;
        let outcome = auth
            .create_user("ali", &SecretString::new("hunter2"), true)
            .await
            .unwrap();
        assert_eq!(outcome, CreateUserOutcome::Created);
        // The created user can log in and is an admin.
        let user = auth
            .authenticate("ali", &SecretString::new("hunter2"))
            .await
            .unwrap();
        assert_eq!(user.name, "ali");
        let rec = auth.users().lookup_by_name("ali").await.unwrap();
        assert!(rec.policy.admin);
    }

    #[tokio::test]
    async fn create_user_defaults_to_non_admin() {
        let auth = fresh().await;
        auth.create_user("bob", &SecretString::new("pw"), false)
            .await
            .unwrap();
        let rec = auth.users().lookup_by_name("bob").await.unwrap();
        assert!(!rec.policy.admin);
    }

    #[tokio::test]
    async fn create_user_is_idempotent_on_name_collision() {
        let auth = fresh().await;
        auth.create_user("ali", &SecretString::new("hunter2"), true)
            .await
            .unwrap();
        let again = auth
            .create_user("ali", &SecretString::new("different"), false)
            .await
            .unwrap();
        assert_eq!(again, CreateUserOutcome::AlreadyExists);
        // The original password + admin flag are left untouched.
        let user = auth
            .authenticate("ali", &SecretString::new("hunter2"))
            .await
            .unwrap();
        assert_eq!(user.name, "ali");
    }

    mod throttle {
        use super::super::*;
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        use std::net::Ipv4Addr;

        fn cfg() -> LoginThrottleConfig {
            LoginThrottleConfig {
                max_failures_per_user: 3,
                max_failures_per_ip: 5,
                window_secs: 60,
                max_backoff_secs: 8,
            }
        }

        fn ip(n: u8) -> IpAddr {
            IpAddr::V4(Ipv4Addr::new(192, 0, 2, n))
        }

        fn secs(n: u64) -> Duration {
            Duration::from_secs(n)
        }

        /// One failed attempt: admitted, then dropped unsettled.
        fn fail(t: &LoginThrottle, user: &str, from: IpAddr, at: Instant) {
            drop(t.begin(user, from, at).expect("admitted"));
        }

        /// `n` failures spaced by whatever backoff applies, so each is
        /// admitted; returns the time of the last one.
        fn fail_paced(
            t: &LoginThrottle,
            user: &str,
            from: IpAddr,
            n: u32,
            mut at: Instant,
        ) -> Instant {
            for _ in 0..n {
                loop {
                    match t.begin(user, from, at) {
                        Ok(a) => {
                            drop(a);
                            break;
                        }
                        Err(r) => at += secs(r.secs),
                    }
                }
            }
            at
        }

        #[test]
        fn allows_up_to_the_threshold_then_refuses_with_a_retry_after() {
            let t = LoginThrottle::new(cfg());
            let t0 = Instant::now();
            for _ in 0..3 {
                fail(&t, "bob", ip(1), t0);
            }
            assert_eq!(
                t.begin("bob", ip(1), t0).unwrap_err(),
                RetryAfter {
                    reason: ThrottleReason::User,
                    secs: 1
                }
            );
            assert!(t.begin("bob", ip(1), t0 + secs(1)).is_ok());
        }

        #[test]
        fn backoff_doubles_per_failure_and_is_capped() {
            let t = LoginThrottle::new(cfg());
            let mut at = Instant::now();
            let mut waits = Vec::new();
            for _ in 0..8 {
                // Wait out whatever is asked, fail once, then see the next ask.
                at = fail_paced(&t, "bob", ip(1), 1, at);
                // Probe without leaving a reservation behind.
                waits.push(match t.begin("bob", ip(1), at) {
                    Ok(a) => {
                        a.abandon();
                        None
                    }
                    Err(r) => Some(r.secs),
                });
            }
            assert_eq!(
                waits,
                [
                    None,
                    None,
                    Some(1),
                    Some(2),
                    Some(4),
                    Some(8),
                    Some(8),
                    Some(8)
                ]
            );
        }

        #[test]
        fn wait_shrinks_as_time_passes_and_rounds_up() {
            let t = LoginThrottle::new(cfg());
            let last = fail_paced(&t, "bob", ip(1), 5, Instant::now()); // 4 s delay now
            let r = t
                .begin("bob", ip(1), last + Duration::from_millis(1500))
                .unwrap_err();
            assert_eq!(r.secs, 3, "2.5 s left rounds up to 3");
        }

        #[test]
        fn failures_are_forgotten_after_the_window() {
            let t = LoginThrottle::new(cfg());
            let last = fail_paced(&t, "bob", ip(1), 6, Instant::now());
            let a = t
                .begin("bob", ip(1), last + secs(60))
                .expect("window lapsed");
            assert_eq!(a.counts(), FailureCounts { user: 1, ip: 1 });
        }

        #[test]
        fn success_clears_that_user_only() {
            let t = LoginThrottle::new(cfg());
            let t0 = Instant::now();
            for _ in 0..2 {
                fail(&t, "bob", ip(1), t0);
            }
            for _ in 0..3 {
                fail(&t, "amy", ip(2), t0);
            }
            t.begin("bob", ip(1), t0).unwrap().succeeded();
            assert_eq!(
                t.begin("bob", ip(1), t0).unwrap().counts().user,
                1,
                "bob's count restarted"
            );
            assert!(t.begin("amy", ip(2), t0).is_err(), "other users untouched");
        }

        /// Without trusted proxies every client may share the ingress's
        /// address, so the address limit is off and only the user limit holds.
        #[test]
        fn without_per_ip_one_address_is_never_held_but_a_user_still_is() {
            let t = LoginThrottle::new(cfg()).with_per_ip(false);
            let t0 = Instant::now();
            for i in 0..50 {
                fail(&t, &format!("u{i}"), ip(7), t0);
            }
            assert!(
                t.begin("fresh", ip(7), t0).is_ok(),
                "address must not be held"
            );
            for _ in 0..3 {
                fail(&t, "amy", ip(8), t0);
            }
            assert_eq!(
                t.begin("amy", ip(9), t0).unwrap_err().reason,
                ThrottleReason::User
            );
        }

        #[test]
        fn a_valid_account_cannot_reset_the_address_budget() {
            let t = LoginThrottle::new(cfg());
            let t0 = Instant::now();
            // Four guesses at other users from one address (budget is 5).
            for u in ["a", "b", "c", "d"] {
                fail(&t, u, ip(7), t0);
            }
            // The attacker logs into its own account in between.
            t.begin("mine", ip(7), t0).unwrap().succeeded();
            // That success must not have wiped the four: one more guess uses
            // the last of the budget and the address is then held.
            fail(&t, "e", ip(7), t0);
            let r = t.begin("fresh", ip(7), t0).unwrap_err();
            assert_eq!(r.reason, ThrottleReason::Ip);
            // The address count still decays with the window.
            assert!(t.begin("fresh", ip(7), t0 + secs(60)).is_ok());
        }

        #[test]
        fn an_abandoned_attempt_is_not_counted() {
            let t = LoginThrottle::new(cfg());
            let t0 = Instant::now();
            for _ in 0..10 {
                t.begin("bob", ip(1), t0).unwrap().abandon();
            }
            assert_eq!(t.sizes(), (0, 0));
        }

        #[test]
        fn user_and_ip_limits_are_independent() {
            let t = LoginThrottle::new(cfg());
            let t0 = Instant::now();
            // One user guessed from three addresses: the user is held, the
            // addresses and other users are not.
            for n in 1..=3 {
                fail(&t, "bob", ip(n), t0);
            }
            let r = t.begin("bob", ip(9), t0).unwrap_err();
            assert_eq!(r.reason, ThrottleReason::User);
            assert!(t.begin("amy", ip(9), t0).is_ok());
            // One address spraying five usernames: the address is held, and
            // no single username is.
            for u in ["a", "b", "c", "d", "e"] {
                fail(&t, u, ip(7), t0);
            }
            let r = t.begin("fresh", ip(7), t0).unwrap_err();
            assert_eq!(r.reason, ThrottleReason::Ip);
            assert!(t.begin("fresh", ip(8), t0).is_ok());
        }

        #[test]
        fn usernames_are_case_insensitive() {
            let t = LoginThrottle::new(cfg());
            let t0 = Instant::now();
            fail(&t, "Bob", ip(1), t0);
            fail(&t, "BOB", ip(2), t0);
            fail(&t, "bob", ip(3), t0);
            assert!(t.begin("bOb", ip(4), t0).is_err());
        }

        #[test]
        fn ipv6_clients_share_a_slash_64() {
            let t = LoginThrottle::new(cfg());
            let t0 = Instant::now();
            let a: IpAddr = "2001:db8:1:2::1".parse().unwrap();
            let b: IpAddr = "2001:db8:1:2:ffff::9".parse().unwrap();
            let other: IpAddr = "2001:db8:1:3::1".parse().unwrap();
            for (i, u) in ["a", "b", "c", "d", "e"].iter().enumerate() {
                fail(&t, u, if i % 2 == 0 { a } else { b }, t0);
            }
            assert!(t.begin("fresh", a, t0).is_err());
            assert!(t.begin("fresh", b, t0).is_err());
            assert!(t.begin("fresh", other, t0).is_ok());
        }

        #[test]
        fn memory_is_bounded_when_usernames_are_sprayed() {
            let t = LoginThrottle::new(cfg());
            let t0 = Instant::now();
            for i in 0..(MAX_ENTRIES + 500) {
                let a = IpAddr::V4(Ipv4Addr::from(u32::try_from(i).unwrap()));
                fail(
                    &t,
                    &format!("user{i}"),
                    a,
                    t0 + Duration::from_millis(i as u64),
                );
            }
            let (users, ips) = t.sizes();
            assert!(users <= MAX_ENTRIES && ips <= MAX_ENTRIES, "{users} {ips}");
            // The newest entry survived; the stalest was the one evicted.
            assert!(!t.lock().users.contains_key("user0"));
            assert!(t
                .lock()
                .users
                .contains_key(&format!("user{}", MAX_ENTRIES + 499)));
        }

        /// Security review of #464: filling the table with fresh usernames
        /// must not evict a throttled victim and hand back its budget.
        #[test]
        fn spraying_usernames_does_not_evict_a_throttled_user() {
            let t = LoginThrottle::new(cfg()).with_per_ip(false);
            let t0 = Instant::now();
            for _ in 0..3 {
                fail(&t, "victim", ip(1), t0);
            }
            assert!(t.begin("victim", ip(1), t0).is_err());
            for i in 0..(MAX_ENTRIES + 10) {
                fail(
                    &t,
                    &format!("junk{i}"),
                    ip(2),
                    t0 + Duration::from_millis(1),
                );
            }
            // The victim is the stalest key, but still held.
            assert!(
                t.begin("victim", ip(1), t0 + Duration::from_millis(1))
                    .is_err(),
                "the victim's counter was evicted"
            );
        }

        #[test]
        fn very_long_usernames_do_not_make_big_keys() {
            let t = LoginThrottle::new(cfg());
            let t0 = Instant::now();
            let long = "x".repeat(100_000);
            fail(&t, &long, ip(1), t0);
            assert!(t.lock().users.keys().all(|k| k.len() <= MAX_KEY_CHARS));
        }

        #[test]
        fn attempts_in_flight_count_against_the_budget() {
            // Sequentially: the first `threshold` attempts are admitted and
            // still running (nothing settled); every further one is refused.
            let t = LoginThrottle::new(cfg());
            let t0 = Instant::now();
            let held: Vec<_> = (0..50).map(|_| t.begin("bob", ip(1), t0)).collect();
            assert_eq!(held.iter().filter(|r| r.is_ok()).count(), 3);
        }

        #[test]
        fn concurrent_attempts_cannot_exceed_the_budget() {
            let t = LoginThrottle::new(cfg());
            let t0 = Instant::now();
            let admitted = std::sync::atomic::AtomicUsize::new(0);
            let go = std::sync::Barrier::new(16);
            std::thread::scope(|s| {
                for _ in 0..16 {
                    s.spawn(|| {
                        go.wait();
                        for _ in 0..20 {
                            // Held until the thread ends: an unfinished hash.
                            if let Ok(a) = t.begin("bob", ip(1), t0) {
                                admitted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                std::mem::forget(a);
                            }
                        }
                    });
                }
            });
            assert_eq!(
                admitted.load(std::sync::atomic::Ordering::SeqCst),
                3,
                "only max_failures_per_user guesses may be in flight"
            );
        }

        #[test]
        fn reason_labels_are_distinct_and_stable() {
            let labels = [ThrottleReason::User.label(), ThrottleReason::Ip.label()];
            assert_eq!(labels, ["user", "ip"]);
        }

        fn throttled_count(rec: &DebuggingRecorder, reason: &str) -> u64 {
            rec.snapshotter()
                .snapshot()
                .into_vec()
                .into_iter()
                .find_map(|(key, _, _, v)| {
                    let hit = key.key().name() == "pharos_login_throttled_total"
                        && key
                            .key()
                            .labels()
                            .any(|l| l.key() == "reason" && l.value() == reason);
                    match v {
                        DebugValue::Counter(n) if hit => Some(n),
                        _ => None,
                    }
                })
                .unwrap_or(0)
        }

        #[derive(Clone, Default)]
        struct Buf(std::sync::Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buf {
            type Writer = Buf;
            fn make_writer(&'a self) -> Buf {
                self.clone()
            }
        }

        #[test]
        fn every_refusal_is_counted_by_reason_and_warned_with_its_context() {
            let rec = DebuggingRecorder::new();
            let _m = metrics::set_default_local_recorder(&rec);
            let buf = Buf::default();
            let sub = tracing_subscriber::fmt()
                .with_writer(buf.clone())
                .with_ansi(false)
                .with_max_level(tracing::Level::DEBUG)
                .finish();
            let _g = tracing::subscriber::set_default(sub);

            let t = LoginThrottle::new(cfg());
            let t0 = Instant::now();
            for _ in 0..3 {
                fail(&t, "Mallory", ip(1), t0);
            }
            assert!(t.begin("mallory", ip(1), t0).is_err());
            let log = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();

            assert!(log.contains("login failed"), "failure is visible: {log}");
            assert!(log.contains("user_failures=3"), "{log}");
            let warn = log
                .lines()
                .find(|l| l.contains("login throttled"))
                .unwrap_or_else(|| panic!("no throttle WARN in {log}"));
            for want in [
                "WARN",
                "reason=\"user\"",
                "user=mallory",
                "client_ip=192.0.2.1",
                "retry_after_secs=1",
            ] {
                assert!(warn.contains(want), "missing {want} in {warn}");
            }
            assert_eq!(throttled_count(&rec, "user"), 1);
        }

        #[test]
        fn failure_labels_are_distinct_and_stable() {
            let labels: Vec<_> = LoginFailure::ALL.iter().map(|f| f.label()).collect();
            assert_eq!(
                labels,
                [
                    "unknown_user",
                    "bad_password",
                    "disabled",
                    "throttled",
                    "ambiguous_name",
                    "unjudged"
                ]
            );
            let mut sorted = labels.clone();
            sorted.sort_unstable();
            sorted.dedup();
            assert_eq!(sorted.len(), labels.len(), "labels collide");
        }

        #[test]
        fn name_mismatch_compares_the_typed_name_with_the_stored_one() {
            let m = NameMismatch::between;
            assert_eq!(m("ali", "ali"), NameMismatch::None);
            assert_eq!(m("Ali", "ali"), NameMismatch::Case);
            assert_eq!(m(" ali ", "ali"), NameMismatch::Whitespace);
            assert_eq!(m(" Ali", "ali"), NameMismatch::CaseAndWhitespace);
            let labels = [
                NameMismatch::None.label(),
                NameMismatch::Case.label(),
                NameMismatch::Whitespace.label(),
                NameMismatch::CaseAndWhitespace.label(),
            ];
            assert_eq!(
                labels,
                ["none", "case", "whitespace", "case_and_whitespace"]
            );
        }

        /// One snapshot: reading a `DebuggingRecorder` resets its counters.
        fn failed_counts(rec: &DebuggingRecorder) -> HashMap<String, u64> {
            rec.snapshotter()
                .snapshot()
                .into_vec()
                .into_iter()
                .filter(|(key, ..)| key.key().name() == "pharos_login_failed_total")
                .filter_map(|(key, _, _, v)| {
                    let reason = key.key().labels().find(|l| l.key() == "reason")?;
                    match v {
                        DebugValue::Counter(n) => Some((reason.value().to_owned(), n)),
                        _ => None,
                    }
                })
                .collect()
        }

        /// Each refusal kind is counted under its own reason and logged with
        /// the reason and the typed length, never the typed name.
        #[tokio::test]
        async fn a_failed_login_says_why_without_echoing_the_name() {
            let rec = DebuggingRecorder::new();
            let _m = metrics::set_default_local_recorder(&rec);
            let buf = Buf::default();
            let sub = tracing_subscriber::fmt()
                .with_writer(buf.clone())
                .with_ansi(false)
                .with_max_level(tracing::Level::DEBUG)
                .finish();
            let _g = tracing::subscriber::set_default(sub);

            let auth = super::fresh().await;
            super::seed(&auth, "ali", "hunter2").await;
            let off = super::seed(&auth, "off", "hunter2").await;
            auth.users()
                .set_policy(
                    off.id,
                    pharos_core::UserPolicy {
                        is_disabled: true,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let t = LoginThrottle::new(cfg());
            let pw = SecretString::new("hunter2");
            let bad = SecretString::new("nope");

            for (name, password) in [("Nobody", &pw), ("ali", &bad), ("off", &pw)] {
                let r = t.verify(&auth, name, password, ip(1)).await;
                assert!(matches!(r, Err(LoginRefusal::Invalid)), "{name}: {r:?}");
            }
            let t0 = Instant::now();
            for _ in 0..3 {
                fail(&t, "mallory", ip(2), t0);
            }
            let r = t.verify(&auth, "mallory", &pw, ip(2)).await;
            assert!(matches!(r, Err(LoginRefusal::Throttled(_))), "{r:?}");

            let log = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
            let line = |reason: &str| {
                log.lines()
                    .find(|l| {
                        l.contains("login failed") && l.contains(&format!("reason=\"{reason}\""))
                    })
                    .unwrap_or_else(|| panic!("no login failed line for {reason} in {log}"))
                    .to_owned()
            };
            assert!(line("unknown_user").contains("name_len=6"), "{log}");
            assert!(
                line("unknown_user").contains("name_mismatch=\"none\""),
                "{log}"
            );
            assert!(line("bad_password").contains("name_len=3"), "{log}");
            line("disabled");
            assert!(!log.contains("Nobody"), "typed name echoed: {log}");
            let counts = failed_counts(&rec);
            for reason in ["unknown_user", "bad_password", "disabled", "throttled"] {
                assert_eq!(counts.get(reason), Some(&1), "{reason}: {counts:?}");
            }
        }

        #[tokio::test]
        async fn an_empty_password_refusal_does_not_echo_the_name() {
            let buf = Buf::default();
            let sub = tracing_subscriber::fmt()
                .with_writer(buf.clone())
                .with_ansi(false)
                .with_max_level(tracing::Level::DEBUG)
                .finish();
            let _g = tracing::subscriber::set_default(sub);
            let auth = super::fresh().await;
            let t = LoginThrottle::new(cfg());
            let r = t
                .verify(&auth, "PastedSecret", &SecretString::new(""), ip(3))
                .await;
            assert!(matches!(r, Err(LoginRefusal::Invalid)), "{r:?}");
            let log = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
            assert!(
                log.lines()
                    .any(|l| l.contains("reason=\"empty_password\"") && l.contains("name_len=12")),
                "{log}"
            );
            assert!(!log.contains("PastedSecret"), "typed name echoed: {log}");
        }

        #[test]
        fn ip_refusals_are_counted_under_their_own_label() {
            let rec = DebuggingRecorder::new();
            let _m = metrics::set_default_local_recorder(&rec);
            let t = LoginThrottle::new(cfg());
            let t0 = Instant::now();
            for u in ["a", "b", "c", "d", "e"] {
                fail(&t, u, ip(7), t0);
            }
            assert!(t.begin("fresh", ip(7), t0).is_err());
            assert_eq!(throttled_count(&rec, "ip"), 1);
        }
    }
}
