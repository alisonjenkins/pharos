//! 051 FR-902 — guest passes for watching together (ADR-0173).
//!
//! A member of a group mints a pass for that group with a guest's name. The
//! link is `/ui/guest#<id>.<secret>`: the browser never sends a fragment, and
//! the guest page then POSTs id and secret in a body to
//! `/pharos/guest/redeem`, which answers a token of scope
//! [`TokenScope::Guest`]. The guest joins the group as a member whose user is
//! the minter for every visibility check, labelled "<name> (guest)"; it may
//! pause, unpause and seek, and nothing that changes the queue.
//!
//! What this module decides, and the signal each decision leaves:
//! - every pass event counts once under `pharos_guest_pass_total{outcome}`
//!   and writes one audit line (`guest pass event`) carrying the pass id,
//!   the group id, the minter and the reason. The secret never reaches a log:
//!   only its SHA-256 is kept, and only in the store.
//! - the limits (T2, T8): 3 live passes per minter per group, 8 per group, 10
//!   minted per user per hour; redeems throttled per client address and per
//!   pass id; 5 wrong secrets lock a pass.
//! - the lifetimes (T7): an unredeemed pass ends 12 h after minting; a
//!   redeemed guest's token 8 h after redemption, or when the group ends, the
//!   pass is revoked, or the minter loses access, whichever is first. Every
//!   ending revokes the pass's root token (the guest's token is its child)
//!   and announces the minter, so the guest's native socket closes.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use pharos_core::{
    GuestPassId, GuestPassRecord, GuestPassStore, SecretString, TokenId, TokenScope, TokenStore,
    User, UserId,
};
use pharos_sync::group::{GroupHandle, GroupMsg};
use pharos_sync::messages::{GroupId, ServerMsg};
use sha2::{Digest, Sha256};

use crate::api::jellyfin::syncplay::{sync_play_allows, SyncPlayNeed};
use crate::services::auth::{RevokeCause, TokenRefusal};
use crate::state::AppState;
use crate::sync_recovery::{locate_group, GroupLocation};

/// Live passes one member may hold for one group (T8).
pub const MAX_LIVE_PER_MINTER_PER_GROUP: usize = 3;
/// Live passes one group may hold, whoever minted them (T8).
pub const MAX_LIVE_PER_GROUP: usize = 8;
/// Passes one user may mint in an hour, revoked ones included (T8).
pub const MINTS_PER_HOUR: u32 = 10;
const MINT_WINDOW_SECS: i64 = 3600;
/// Wrong secrets that lock a pass for good (T2).
pub const LOCK_AFTER_FAILURES: i32 = 5;
/// How long an unredeemed pass can be redeemed.
pub const UNREDEEMED_TTL_SECS: i64 = 12 * 3600;
/// How long a redeemed guest's token lives at most.
pub const REDEEMED_TTL_SECS: i64 = 8 * 3600;
/// The per-pass root outlives any child it can have: a pass redeemed at the
/// last moment still gets its full evening.
const ROOT_TTL_SECS: i64 = UNREDEEMED_TTL_SECS + REDEEMED_TTL_SECS;
/// Longest guest name, in characters (T12).
pub const MAX_NAME_CHARS: usize = 32;
/// What every guest's name is shown with (T12).
pub const GUEST_SUFFIX: &str = " (guest)";
/// Redeem attempts one client address may make per [`REDEEM_WINDOW`].
pub const REDEEMS_PER_IP: usize = 10;
/// Redeem attempts on one pass id per [`REDEEM_WINDOW`], whoever makes them.
pub const REDEEMS_PER_PASS: usize = 5;
pub const REDEEM_WINDOW: Duration = Duration::from_secs(60);
/// The device of a redeemed guest's token: one per pass, so a guest is one
/// member, and the minter's session count sees one session per guest.
pub const GUEST_DEVICE_PREFIX: &str = "pharos-guest-";
/// The device of a pass's root token, which nobody ever holds.
const ROOT_DEVICE_PREFIX: &str = "pharos-guestpass-";
/// How often the sweeper looks for passes to end.
const SWEEP_EVERY: Duration = Duration::from_secs(60);
/// Rows older than this are deleted; their tokens ended long before.
const PRUNE_AFTER_SECS: i64 = 7 * 24 * 3600;
/// Keys a throttle keeps before idle ones are dropped.
const THROTTLE_PRUNE_AT: usize = 4096;

/// Every way a pass event ends: the `outcome` label of
/// `pharos_guest_pass_total`. The first ten are ADR-0173's; the last three
/// name the refusals it did not list, so no refusal is uncounted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Outcome {
    Minted,
    Redeemed,
    RefusedLimit,
    RefusedSecret,
    RefusedLocked,
    RefusedExpired,
    RefusedUsed,
    Revoked,
    Expired,
    GroupEnded,
    /// `[together] guest_passes = false`.
    RefusedDisabled,
    /// A name that is empty, too long, unprintable or a member's.
    RefusedInvalid,
    /// A caller who may not mint (T9), or a minter who lost group access.
    RefusedNotPermitted,
    /// What decides the request could not be read (the group held by
    /// another replica); nothing is ended on its account.
    RefusedUnavailable,
}

impl Outcome {
    pub const ALL: [Outcome; 14] = [
        Outcome::Minted,
        Outcome::Redeemed,
        Outcome::RefusedLimit,
        Outcome::RefusedSecret,
        Outcome::RefusedLocked,
        Outcome::RefusedExpired,
        Outcome::RefusedUsed,
        Outcome::Revoked,
        Outcome::Expired,
        Outcome::GroupEnded,
        Outcome::RefusedDisabled,
        Outcome::RefusedInvalid,
        Outcome::RefusedNotPermitted,
        Outcome::RefusedUnavailable,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Outcome::Minted => "minted",
            Outcome::Redeemed => "redeemed",
            Outcome::RefusedLimit => "refused_limit",
            Outcome::RefusedSecret => "refused_secret",
            Outcome::RefusedLocked => "refused_locked",
            Outcome::RefusedExpired => "refused_expired",
            Outcome::RefusedUsed => "refused_used",
            Outcome::Revoked => "revoked",
            Outcome::Expired => "expired",
            Outcome::GroupEnded => "group_ended",
            Outcome::RefusedDisabled => "refused_disabled",
            Outcome::RefusedInvalid => "refused_invalid",
            Outcome::RefusedNotPermitted => "refused_not_permitted",
            Outcome::RefusedUnavailable => "refused_unavailable",
        }
    }
}

/// Counts `outcome` and writes its one audit line. `reason` is a fixed
/// string or a value that names the cause; never the secret.
pub fn record(
    outcome: Outcome,
    pass: Option<GuestPassId>,
    group: Option<&str>,
    minter: Option<UserId>,
    reason: &str,
) {
    metrics::counter!("pharos_guest_pass_total", "outcome" => outcome.label()).increment(1);
    let pass = pass.map(|p| p.to_string()).unwrap_or_default();
    let minter = minter.map(|m| m.0.simple().to_string()).unwrap_or_default();
    let group = group.unwrap_or("");
    match outcome {
        Outcome::Minted
        | Outcome::Redeemed
        | Outcome::Revoked
        | Outcome::Expired
        | Outcome::GroupEnded => tracing::info!(
            audit = true,
            outcome = outcome.label(),
            pass_id = %pass,
            group_id = group,
            minter = %minter,
            reason,
            "guest pass event"
        ),
        _ => tracing::warn!(
            audit = true,
            outcome = outcome.label(),
            pass_id = %pass,
            group_id = group,
            minter = %minter,
            reason,
            "guest pass event"
        ),
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Lowercase hex SHA-256 of `secret`: what the store keeps.
pub fn hash_secret(secret: &str) -> String {
    let digest = Sha256::digest(secret.as_bytes());
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Equality that takes the same time wherever the first difference is.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// 256 random bits as 64 hex digits.
fn new_secret() -> Result<String, getrandom::Error> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)?;
    let mut out = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
}

/// The device a redeemed pass's token is bound to.
pub fn guest_device(pass: GuestPassId) -> String {
    format!("{GUEST_DEVICE_PREFIX}{pass}")
}

/// The name a guest is shown by: always with "(guest)" (T12).
pub fn guest_label(name: &str) -> String {
    format!("{name}{GUEST_SUFFIX}")
}

/// The hub key of the guest's group membership: the minter folded into the
/// pass's device, as every member's key is.
pub fn guest_member_key(minter: UserId, pass: GuestPassId) -> String {
    format!("{}:{}", minter.0.simple(), guest_device(pass))
}

/// The guest's member id in its group, as the member strip shows it.
pub fn guest_member_id(minter: UserId, pass: GuestPassId) -> String {
    pharos_sync::hub::member_id_for_device(&guest_member_key(minter, pass)).to_string()
}

/// A character that could make one name look like another: controls, and
/// the invisible and direction-changing format characters.
fn unprintable(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{115F}' | '\u{1160}' | '\u{17B4}'
            | '\u{17B5}' | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}' | '\u{3164}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}'
            | '\u{FFA0}' | '\u{FFF0}'..='\u{FFFF}')
}

/// The guest name as stored, or why it cannot be: 1 to 32 printable
/// characters after trimming (T12).
pub fn clean_name(name: &str) -> Result<String, &'static str> {
    let name = name.trim();
    if name.is_empty() {
        return Err("empty");
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err("longer than 32 characters");
    }
    if name.chars().any(unprintable) {
        return Err("unprintable character");
    }
    Ok(name.to_owned())
}

/// Whether `name` (or its shown label) matches any of `taken`, ignoring case.
fn name_taken<'a>(name: &str, taken: impl IntoIterator<Item = &'a str>) -> bool {
    let name = name.to_lowercase();
    let label = guest_label(&name);
    taken.into_iter().any(|t| {
        let t = t.trim().to_lowercase();
        t == name || t == label
    })
}

/// A sliding-window counter per key: at most `max` events per `window`.
#[derive(Debug)]
struct WindowThrottle<K> {
    max: usize,
    window: Duration,
    seen: Mutex<HashMap<K, VecDeque<Instant>>>,
}

impl<K: std::hash::Hash + Eq + Clone> WindowThrottle<K> {
    fn new(max: usize, window: Duration) -> Self {
        Self {
            max,
            window,
            seen: Mutex::new(HashMap::new()),
        }
    }

    /// Counts one event for `key`, or answers how many seconds until one
    /// more is allowed.
    fn take(&self, key: &K, now: Instant) -> Result<(), u64> {
        let mut seen = self
            .seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen.len() >= THROTTLE_PRUNE_AT {
            let window = self.window;
            seen.retain(|_, q| q.back().is_some_and(|t| now.duration_since(*t) < window));
        }
        let q = seen.entry(key.clone()).or_default();
        while q
            .front()
            .is_some_and(|t| now.duration_since(*t) >= self.window)
        {
            q.pop_front();
        }
        if q.len() >= self.max {
            let wait = q.front().map_or(self.window, |t| {
                self.window.saturating_sub(now.duration_since(*t))
            });
            return Err(wait.as_secs().max(1));
        }
        q.push_back(now);
        Ok(())
    }
}

/// The feature switch and the redeem throttles, shared by every worker.
#[derive(Debug)]
pub struct GuestPasses {
    enabled: AtomicBool,
    per_ip: WindowThrottle<IpAddr>,
    per_pass: WindowThrottle<GuestPassId>,
    /// Held from a mint's limit checks to its insert, so two mints cannot
    /// both pass the checks and both insert. A mint runs only on the replica
    /// that owns the group (a remote handle answers no snapshot, and the
    /// mint is refused there), so the group caps hold across replicas.
    mint_lock: tokio::sync::Mutex<()>,
}

impl Default for GuestPasses {
    fn default() -> Self {
        Self {
            enabled: AtomicBool::new(true),
            per_ip: WindowThrottle::new(REDEEMS_PER_IP, REDEEM_WINDOW),
            per_pass: WindowThrottle::new(REDEEMS_PER_PASS, REDEEM_WINDOW),
            mint_lock: tokio::sync::Mutex::new(()),
        }
    }
}

impl GuestPasses {
    /// `[together] guest_passes`.
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
        metrics::gauge!("pharos_guest_passes_enabled").set(f64::from(u8::from(enabled)));
        tracing::info!(enabled, "guest passes switch");
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }
}

/// Why [`mint`] made no pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MintRefusal {
    Disabled,
    /// The caller may not create groups, or is a guest or a scoped token (T9).
    NotPermitted,
    /// The name is unusable; the reason is fixed text.
    Name(&'static str),
    /// A live-pass cap: `name` is which, `held` of at most `max`.
    Limit {
        name: &'static str,
        held: u64,
        max: u64,
    },
    /// Minted [`MINTS_PER_HOUR`] already; try again in this many seconds.
    Rate {
        retry_after_secs: u64,
    },
    /// The group has ended.
    GroupGone,
    /// The store, the token store or the random source failed.
    Unavailable(String),
}

/// A new pass: its row, and the link holding the secret, shown once.
#[derive(Debug)]
pub struct Minted {
    pub record: GuestPassRecord,
    /// `/ui/guest#<id>.<secret>`, relative to the server's origin.
    pub link: SecretString,
}

/// Mints a pass for `group` named `name`, for `minter`, a member of it on a
/// full token. The caller has checked that `minter` is in the group.
///
/// Every refusal is counted once (V1614): the named ones where they are
/// decided, an unavailable store or group here (CodeRabbit 5080808520).
pub async fn mint(
    state: &AppState,
    minter: &User,
    group: &GroupHandle,
    name: &str,
) -> Result<Minted, MintRefusal> {
    let result = mint_inner(state, minter, group, name).await;
    if let Err(MintRefusal::Unavailable(detail)) = &result {
        let gid = group.group_id.to_string();
        record(
            Outcome::RefusedUnavailable,
            None,
            Some(&gid),
            Some(minter.id),
            detail,
        );
    }
    result
}

async fn mint_inner(
    state: &AppState,
    minter: &User,
    group: &GroupHandle,
    name: &str,
) -> Result<Minted, MintRefusal> {
    let gid = group.group_id.to_string();
    let refuse = |outcome: Outcome, refusal: MintRefusal, reason: &str| {
        record(outcome, None, Some(&gid), Some(minter.id), reason);
        Err(refusal)
    };
    if !state.guest_passes.enabled() {
        return refuse(
            Outcome::RefusedDisabled,
            MintRefusal::Disabled,
            "switched off",
        );
    }
    if !sync_play_allows(minter, SyncPlayNeed::Create, "guest_pass_mint") {
        return refuse(
            Outcome::RefusedNotPermitted,
            MintRefusal::NotPermitted,
            "minter may not create groups",
        );
    }
    let name = match clean_name(name) {
        Ok(name) => name,
        Err(why) => return refuse(Outcome::RefusedInvalid, MintRefusal::Name(why), why),
    };
    let Some(snapshot) = group.snapshot().await else {
        // A closed actor has ended; an open handle that answers no
        // snapshot is another replica's, which cannot be read from here.
        if group.tx.is_closed() {
            return refuse(
                Outcome::RefusedExpired,
                MintRefusal::GroupGone,
                "group ended",
            );
        }
        return Err(MintRefusal::Unavailable(
            "group snapshot unanswered: the group is held by another replica".into(),
        ));
    };
    let _checked = state.guest_passes.mint_lock.lock().await;
    let now = unix_now();
    let minted = state
        .stores
        .count_guest_passes_minted_since(minter.id, now - MINT_WINDOW_SECS)
        .await
        .map_err(|e| MintRefusal::Unavailable(e.to_string()))?;
    if minted >= MINTS_PER_HOUR {
        let reason = format!("minted {minted} in the last hour, at most {MINTS_PER_HOUR}");
        return refuse(
            Outcome::RefusedLimit,
            MintRefusal::Rate {
                retry_after_secs: MINT_WINDOW_SECS.unsigned_abs(),
            },
            &reason,
        );
    }
    let passes = state
        .stores
        .guest_passes_for_group(&gid)
        .await
        .map_err(|e| MintRefusal::Unavailable(e.to_string()))?;
    let live: Vec<&GuestPassRecord> = passes.iter().filter(|p| p.is_live(now)).collect();
    let mine = live.iter().filter(|p| p.minter == minter.id).count();
    if mine >= MAX_LIVE_PER_MINTER_PER_GROUP {
        let reason = format!(
            "minter holds {mine} live passes for the group, at most {MAX_LIVE_PER_MINTER_PER_GROUP}"
        );
        return refuse(
            Outcome::RefusedLimit,
            MintRefusal::Limit {
                name: "guest_passes_per_member",
                held: mine as u64,
                max: MAX_LIVE_PER_MINTER_PER_GROUP as u64,
            },
            &reason,
        );
    }
    if live.len() >= MAX_LIVE_PER_GROUP {
        let reason = format!(
            "group holds {} live passes, at most {MAX_LIVE_PER_GROUP}",
            live.len()
        );
        return refuse(
            Outcome::RefusedLimit,
            MintRefusal::Limit {
                name: "guest_passes_per_group",
                held: live.len() as u64,
                max: MAX_LIVE_PER_GROUP as u64,
            },
            &reason,
        );
    }
    let taken = snapshot
        .participants
        .iter()
        .map(String::as_str)
        .chain(live.iter().map(|p| p.name.as_str()));
    if name_taken(&name, taken) {
        return refuse(
            Outcome::RefusedInvalid,
            MintRefusal::Name("a member of the group has that name"),
            "name taken in the group",
        );
    }
    let secret = new_secret().map_err(|e| MintRefusal::Unavailable(e.to_string()))?;
    let id = GuestPassId::new();
    let scope = TokenScope::Guest { pass: id };
    // The root nobody holds: the guest's token is its child, so revoking it
    // ends the guest whatever has happened since (T7).
    let root = state
        .stores
        .issue_with_ttl(
            minter.id,
            &format!("{ROOT_DEVICE_PREFIX}{id}"),
            ROOT_TTL_SECS,
            scope,
        )
        .await
        .map_err(|e| MintRefusal::Unavailable(e.to_string()))?;
    let pass = GuestPassRecord {
        id,
        group_id: gid.clone(),
        minter: minter.id,
        secret_hash: hash_secret(&secret),
        name,
        created_at: now,
        expires_at: now + UNREDEEMED_TTL_SECS,
        redeemed_at: None,
        device_id: None,
        failed_attempts: 0,
        revoked_at: None,
        revoke_cause: None,
        root_token: root.id.0.clone(),
    };
    if let Err(e) = state.stores.insert_guest_pass(pass.clone()).await {
        let _ = state.stores.revoke_by_id(&root.id).await;
        return Err(MintRefusal::Unavailable(e.to_string()));
    }
    record(
        Outcome::Minted,
        Some(id),
        Some(&gid),
        Some(minter.id),
        "minted",
    );
    Ok(Minted {
        link: SecretString::new(format!("/ui/guest#{id}.{secret}")),
        record: pass,
    })
}

/// Why [`redeem`] issued no token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedeemRefusal {
    Disabled,
    /// Too many attempts from this address or on this pass, or the minter
    /// holds the most sessions they may; retry after this many seconds.
    Limit {
        retry_after_secs: u64,
    },
    /// No such pass, or the wrong secret: one answer for both.
    Secret,
    Locked,
    Used,
    /// Past its window, revoked, or its group has ended.
    Expired,
    /// The minter may no longer join groups, or is gone.
    NotPermitted,
    Unavailable(String),
}

impl RedeemRefusal {
    pub fn outcome(&self) -> Outcome {
        match self {
            RedeemRefusal::Disabled => Outcome::RefusedDisabled,
            RedeemRefusal::Limit { .. } => Outcome::RefusedLimit,
            RedeemRefusal::Secret => Outcome::RefusedSecret,
            RedeemRefusal::Locked => Outcome::RefusedLocked,
            RedeemRefusal::Used => Outcome::RefusedUsed,
            RedeemRefusal::Expired => Outcome::RefusedExpired,
            RedeemRefusal::NotPermitted => Outcome::RefusedNotPermitted,
            RedeemRefusal::Unavailable(_) => Outcome::RefusedUnavailable,
        }
    }
}

/// A redeemed pass: the guest's token, shown once, and what the guest page
/// needs to join.
#[derive(Debug)]
pub struct Redeemed {
    pub token: SecretString,
    pub pass: GuestPassId,
    pub group_id: String,
    /// "<name> (guest)".
    pub label: String,
    /// Unix seconds.
    pub expires_at: i64,
}

/// Redeems pass `id` with `secret` from `client_ip`. `id` and `secret` are
/// the two halves of the link's fragment.
pub async fn redeem(
    state: &AppState,
    client_ip: IpAddr,
    id: &str,
    secret: &SecretString,
) -> Result<Redeemed, RedeemRefusal> {
    let parsed = GuestPassId::parse(id.trim());
    let result = redeem_inner(state, client_ip, parsed, secret).await;
    match &result {
        Ok(_) => {}
        Err((refusal, pass)) => {
            let (group, minter) = pass.as_ref().map_or((None, None), |p| {
                (Some(p.group_id.as_str()), Some(p.minter))
            });
            let reason = match refusal {
                RedeemRefusal::Unavailable(detail) => detail.as_str(),
                RedeemRefusal::Limit { .. } => "throttled",
                RedeemRefusal::Secret if pass.is_none() => "unknown pass",
                RedeemRefusal::Secret => "wrong secret",
                RedeemRefusal::Locked => "locked after wrong secrets",
                RedeemRefusal::Used => "already redeemed",
                RedeemRefusal::Expired => "expired, revoked or group ended",
                RedeemRefusal::NotPermitted => "minter lost group access",
                RedeemRefusal::Disabled => "switched off",
            };
            let reason = format!("{reason}; client {client_ip}");
            record(refusal.outcome(), parsed, group, minter, &reason);
        }
    }
    result.map_err(|(refusal, _)| refusal)
}

type RedeemResult = Result<Redeemed, (RedeemRefusal, Option<Box<GuestPassRecord>>)>;

async fn redeem_inner(
    state: &AppState,
    client_ip: IpAddr,
    id: Option<GuestPassId>,
    secret: &SecretString,
) -> RedeemResult {
    let unavailable = |e: &dyn std::fmt::Display| (RedeemRefusal::Unavailable(e.to_string()), None);
    if !state.guest_passes.enabled() {
        return Err((RedeemRefusal::Disabled, None));
    }
    let now_i = Instant::now();
    state
        .guest_passes
        .per_ip
        .take(&client_ip, now_i)
        .map_err(|retry_after_secs| (RedeemRefusal::Limit { retry_after_secs }, None))?;
    let Some(id) = id else {
        return Err((RedeemRefusal::Secret, None));
    };
    let Some(pass) = state
        .stores
        .guest_pass(id)
        .await
        .map_err(|e| unavailable(&e))?
    else {
        return Err((RedeemRefusal::Secret, None));
    };
    let fail = |r: RedeemRefusal, p: &GuestPassRecord| Err((r, Some(Box::new(p.clone()))));
    // A locked pass answers "locked" whatever the throttle says, so a
    // guess-runner learns it is over rather than to wait and retry.
    if pass.failed_attempts >= LOCK_AFTER_FAILURES {
        return fail(RedeemRefusal::Locked, &pass);
    }
    if let Err(retry_after_secs) = state.guest_passes.per_pass.take(&id, now_i) {
        return fail(RedeemRefusal::Limit { retry_after_secs }, &pass);
    }
    // The secret first: nothing about the pass's state is told to a caller
    // who does not hold it.
    if !same(&hash_secret(secret.expose()), &pass.secret_hash) {
        let failures = state
            .stores
            .record_guest_pass_failure(id)
            .await
            .map_err(|e| unavailable(&e))?
            .unwrap_or(0);
        if failures >= LOCK_AFTER_FAILURES {
            return fail(RedeemRefusal::Locked, &pass);
        }
        return fail(RedeemRefusal::Secret, &pass);
    }
    if pass.revoked_at.is_some() {
        return fail(RedeemRefusal::Expired, &pass);
    }
    if pass.redeemed_at.is_some() {
        return fail(RedeemRefusal::Used, &pass);
    }
    let now = unix_now();
    if now >= pass.expires_at {
        end(state, &pass, Ending::Expired, "unredeemed past its window").await;
        return fail(RedeemRefusal::Expired, &pass);
    }
    match group_now(state, &pass.group_id).await {
        GroupNow::Gone => {
            end(
                state,
                &pass,
                Ending::GroupEnded,
                "group ended before redemption",
            )
            .await;
            return fail(RedeemRefusal::Expired, &pass);
        }
        GroupNow::Unknown(detail) => {
            return Err((RedeemRefusal::Unavailable(detail), Some(Box::new(pass))))
        }
        GroupNow::Live(_) | GroupNow::Elsewhere => {}
    }
    let minter = match crate::services::auth::live_user(&state.stores, pass.minter).await {
        Ok(user) => user,
        Err(TokenRefusal::Unavailable(detail)) => {
            return Err((RedeemRefusal::Unavailable(detail), Some(Box::new(pass))))
        }
        Err(_) => return fail(RedeemRefusal::NotPermitted, &pass),
    };
    if !sync_play_allows(&minter, SyncPlayNeed::Join, "guest_pass_redeem") {
        end(
            state,
            &pass,
            Ending::MinterLostAccess,
            "minter may not join groups",
        )
        .await;
        return fail(RedeemRefusal::NotPermitted, &pass);
    }
    let device = guest_device(id);
    // A guest counts against its minter's sessions (T8).
    let _slot = match crate::services::auth::login_gate(state, &minter, &device).await {
        Ok(slot) => slot,
        Err(crate::services::auth::LoginGateError::Refused(_)) => {
            return fail(
                RedeemRefusal::Limit {
                    retry_after_secs: REDEEM_WINDOW.as_secs(),
                },
                &pass,
            )
        }
        Err(crate::services::auth::LoginGateError::Store(e)) => {
            return Err((
                RedeemRefusal::Unavailable(e.to_string()),
                Some(Box::new(pass)),
            ))
        }
    };
    if !state
        .stores
        .redeem_guest_pass(id, now, &device)
        .await
        .map_err(|e| unavailable(&e))?
    {
        return fail(RedeemRefusal::Used, &pass);
    }
    let issued = state
        .stores
        .issue_child_with_ttl(
            minter.id,
            &device,
            REDEEMED_TTL_SECS,
            TokenScope::Guest { pass: id },
            &TokenId(pass.root_token.clone()),
        )
        .await;
    let issued = match issued {
        Ok(issued) => issued,
        Err(e) => {
            // The pass is spent; end it rather than leave it redeemed with
            // no token.
            end(state, &pass, Ending::Revoked, "token issue failed").await;
            return Err((
                RedeemRefusal::Unavailable(e.to_string()),
                Some(Box::new(pass)),
            ));
        }
    };
    record(
        Outcome::Redeemed,
        Some(id),
        Some(&pass.group_id),
        Some(pass.minter),
        &format!("redeemed by client {client_ip}"),
    );
    Ok(Redeemed {
        token: SecretString::new(issued.secret.0.expose().to_owned()),
        pass: id,
        group_id: pass.group_id.clone(),
        label: guest_label(&pass.name),
        expires_at: issued.expires_at,
    })
}

/// Where a pass's group stands right now.
pub enum GroupNow {
    /// Running here: its handle.
    Live(GroupHandle),
    /// Held as a fresh snapshot or by another replica.
    Elsewhere,
    /// Ended.
    Gone,
    /// The group machinery could not say; nothing is ended on its account.
    Unknown(String),
}

/// [`GroupNow`] for the group with id text `group_id`.
pub async fn group_now(state: &AppState, group_id: &str) -> GroupNow {
    let Ok(gid) = uuid::Uuid::parse_str(group_id).map(GroupId) else {
        return GroupNow::Gone;
    };
    let Some(deps) = state.sync.get() else {
        return GroupNow::Unknown("syncplay not running".into());
    };
    match locate_group(&state.stores, &deps.registry, gid).await {
        Ok(GroupLocation::Live(h)) => {
            if h.tx.is_closed() {
                return GroupNow::Gone;
            }
            if h.snapshot().await.is_some() {
                return GroupNow::Live(h);
            }
            // A remote handle answers no snapshot: the group is another
            // replica's, not ended.
            match deps.registry.is_owned(gid).await {
                Ok(true) => GroupNow::Gone,
                Ok(false) => GroupNow::Elsewhere,
                Err(e) => GroupNow::Unknown(format!("{e:?}")),
            }
        }
        Ok(GroupLocation::Cold) => GroupNow::Elsewhere,
        Ok(GroupLocation::Absent) => GroupNow::Gone,
        Err(e) => GroupNow::Unknown(format!("{e:?}")),
    }
}

/// Why a pass ends: its revoke cause and the outcome it counts under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    /// A non-guest member or an admin revoked it.
    Revoked,
    /// The minter lost access to groups.
    MinterLostAccess,
    /// Its window passed.
    Expired,
    /// Its group dissolved.
    GroupEnded,
}

impl Ending {
    fn outcome(self) -> Outcome {
        match self {
            Ending::Revoked | Ending::MinterLostAccess => Outcome::Revoked,
            Ending::Expired => Outcome::Expired,
            Ending::GroupEnded => Outcome::GroupEnded,
        }
    }

    /// The stored `revoke_cause`.
    pub fn label(self) -> &'static str {
        match self {
            Ending::Revoked => "revoked",
            Ending::MinterLostAccess => "minter_lost_access",
            Ending::Expired => "expired",
            Ending::GroupEnded => "group_ended",
        }
    }
}

/// Ends `pass`: marks it revoked, revokes its root token (and with it the
/// guest's), announces the minter so the guest's native socket re-checks and
/// closes, and takes the guest out of its group. Counted and audited once;
/// a pass already ended is left as it is. Returns whether this call ended it.
pub async fn end(state: &AppState, pass: &GuestPassRecord, ending: Ending, reason: &str) -> bool {
    try_end(state, pass, ending, reason).await.unwrap_or(false)
}

/// [`end`], telling a store failure (`Err`, nothing marked: a later call or
/// the sweeper ends it) from a pass already ended (`Ok(false)`).
///
/// The root token goes first, the pass row after: a token revoke that
/// fails leaves the row unrevoked, so the sweeper (which reads unrevoked
/// passes) tries again, and the guest's session never outlives a pass that
/// shows as ended. Revoking a token already gone is a no-op.
pub async fn try_end(
    state: &AppState,
    pass: &GuestPassRecord,
    ending: Ending,
    reason: &str,
) -> Result<bool, String> {
    let now = unix_now();
    if pass.revoked_at.is_some() {
        return Ok(false);
    }
    if !pass.root_token.is_empty() {
        if let Err(e) = state
            .stores
            .revoke_by_id(&TokenId(pass.root_token.clone()))
            .await
        {
            tracing::warn!(pass_id = %pass.id, error = %e, "guest pass: could not revoke the root token; the pass stays live to be ended again");
            return Err(e.to_string());
        }
    }
    match state
        .stores
        .revoke_guest_pass(pass.id, now, ending.label())
        .await
    {
        Ok(true) => {}
        Ok(false) => return Ok(false),
        Err(e) => {
            tracing::warn!(pass_id = %pass.id, error = %e, "guest pass: could not end pass");
            return Err(e.to_string());
        }
    }
    state
        .revocations
        .announce(pass.minter, RevokeCause::GuestPassEnded);
    eject(state, pass).await;
    record(
        ending.outcome(),
        Some(pass.id),
        Some(&pass.group_id),
        Some(pass.minter),
        reason,
    );
    Ok(true)
}

/// Takes an ended pass's guest out of its group, as a leave: out of the
/// roster, told it left, out of the hub.
async fn eject(state: &AppState, pass: &GuestPassRecord) {
    let Some(deps) = state.sync.get() else {
        return;
    };
    let key = guest_member_key(pass.minter, pass.id);
    let Some(sess) = deps.hub.resolve(&key) else {
        return;
    };
    if let Some(group) = deps.hub.detach_group(&key) {
        let _ = group
            .tx
            .send(GroupMsg::RemoveMember {
                member_id: sess.member_id,
            })
            .await;
    }
    let _ = sess.sink.send(ServerMsg::GroupLeft).await;
    deps.hub.remove_if_current_gen(&key, sess.conn_gen);
    deps.sinks.remove(sess.member_id, sess.conn_gen);
}

/// Why [`revoke_by_member`] did not end a pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RevokeRefusal {
    /// No live pass with that id for this group.
    NotFound,
    Unavailable(String),
}

/// Revokes pass `id` for a non-guest member of `group_id`, or for an admin
/// when `group_id` is `None`. A pass of another group is `NotFound`.
pub async fn revoke_by_member(
    state: &AppState,
    by: &User,
    group_id: Option<&str>,
    id: &str,
) -> Result<(), RevokeRefusal> {
    let Some(id) = GuestPassId::parse(id.trim()) else {
        return Err(RevokeRefusal::NotFound);
    };
    let pass = state
        .stores
        .guest_pass(id)
        .await
        .map_err(|e| RevokeRefusal::Unavailable(e.to_string()))?
        .filter(|p| p.revoked_at.is_none())
        .filter(|p| group_id.is_none_or(|g| g == p.group_id))
        .ok_or(RevokeRefusal::NotFound)?;
    let reason = match group_id {
        Some(_) => format!("revoked by member {}", by.id.0.simple()),
        None => format!("revoked by admin {}", by.id.0.simple()),
    };
    // A pass another call ended meanwhile is ended: done. A store that
    // could not end it is not reported as done.
    try_end(state, &pass, Ending::Revoked, &reason)
        .await
        .map_err(RevokeRefusal::Unavailable)?;
    Ok(())
}

/// The live passes of `group_id` (or of every group for `None`), for the
/// member strip or Manage.
pub async fn live_passes(
    state: &AppState,
    group_id: Option<&str>,
) -> Result<Vec<GuestPassRecord>, String> {
    let now = unix_now();
    let passes = match group_id {
        Some(g) => state.stores.guest_passes_for_group(g).await,
        None => state.stores.unrevoked_guest_passes().await,
    }
    .map_err(|e| e.to_string())?;
    Ok(passes.into_iter().filter(|p| p.is_live(now)).collect())
}

/// A request or call made with a guest token, once its pass checks out: who
/// it acts as and for which group.
#[derive(Debug, Clone, PartialEq)]
pub struct GuestCaller {
    pub pass: GuestPassId,
    pub group_id: String,
    /// The minter, renamed "<name> (guest)": the id and policy are the
    /// minter's, so every visibility check is theirs (T6).
    pub user: User,
}

impl GuestCaller {
    /// The device the guest's membership is keyed by.
    pub fn device(&self) -> String {
        guest_device(self.pass)
    }

    pub fn group(&self) -> Option<GroupId> {
        uuid::Uuid::parse_str(&self.group_id).ok().map(GroupId)
    }
}

/// Checks that `pass`, which `minter`'s guest token names, is still good:
/// the switch on, the pass redeemed and not ended, the minter still allowed
/// into groups. A minter who lost that access ends the pass.
pub async fn guest_caller(
    state: &AppState,
    minter: User,
    pass: GuestPassId,
) -> Result<GuestCaller, TokenRefusal> {
    if !state.guest_passes.enabled() {
        return Err(TokenRefusal::ScopeRestricted);
    }
    let record = state
        .stores
        .guest_pass(pass)
        .await
        .map_err(|e| TokenRefusal::Unavailable(e.to_string()))?
        .ok_or(TokenRefusal::InvalidToken)?;
    if record.revoked_at.is_some() || record.redeemed_at.is_none() || record.minter != minter.id {
        return Err(TokenRefusal::InvalidToken);
    }
    if !sync_play_allows(&minter, SyncPlayNeed::Join, "guest") {
        end(
            state,
            &record,
            Ending::MinterLostAccess,
            "minter may not join groups",
        )
        .await;
        return Err(TokenRefusal::UserRevoked);
    }
    let mut user = minter;
    user.name = guest_label(&record.name);
    Ok(GuestCaller {
        pass,
        group_id: record.group_id,
        user,
    })
}

/// Why a guest may not have an item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemRefusal {
    /// Not in the group's queue right now (T4, T5).
    NotQueued,
    /// The group has ended; the pass is ended with it.
    GroupGone,
    /// The group lives on another replica or the machinery could not say.
    Unavailable(String),
}

impl ItemRefusal {
    pub fn label(&self) -> &'static str {
        match self {
            ItemRefusal::NotQueued => "not_queued",
            ItemRefusal::GroupGone => "group_gone",
            ItemRefusal::Unavailable(_) => "unavailable",
        }
    }
}

/// Whether `item` (an item id as a route spelled it) is in the guest's
/// group's queue right now. The item's visibility is then checked against
/// the minter by the route itself, as for any request.
/// What a guest route needs of its item (ADR-0173 T4, T5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestNeed {
    /// In the group's queue: the art of an item, as the queue shows it.
    Queued,
    /// The item the group is playing now: negotiating and streaming it.
    Playing,
}

impl GuestNeed {
    /// What a route `pattern` needs: images the queue, everything else
    /// (playback info, video and audio streams) the playing item.
    pub fn of_route(pattern: &str) -> Self {
        if pattern.contains("/images/") {
            GuestNeed::Queued
        } else {
            GuestNeed::Playing
        }
    }
}

pub async fn check_queued_item(
    state: &AppState,
    guest: &GuestCaller,
    item: &str,
    need: GuestNeed,
) -> Result<(), ItemRefusal> {
    let canonical = crate::api::jellyfin::items::canonical_wire_id(item);
    let Some(wanted) = pharos_jellyfin_api::dto::parse_item_id(canonical.as_ref()) else {
        return Err(ItemRefusal::NotQueued);
    };
    let handle = match group_now(state, &guest.group_id).await {
        GroupNow::Live(h) => h,
        GroupNow::Gone => {
            if let Ok(Some(pass)) = state.stores.guest_pass(guest.pass).await {
                end(state, &pass, Ending::GroupEnded, "group ended").await;
            }
            return Err(ItemRefusal::GroupGone);
        }
        GroupNow::Elsewhere => return Err(ItemRefusal::Unavailable("group not held here".into())),
        GroupNow::Unknown(detail) => return Err(ItemRefusal::Unavailable(detail)),
    };
    let Some(snapshot) = handle.snapshot().await else {
        return Err(ItemRefusal::GroupGone);
    };
    let allowed = match need {
        GuestNeed::Queued => snapshot
            .queue_item_ids
            .iter()
            .filter_map(|w| pharos_jellyfin_api::dto::parse_item_id(w))
            .any(|q| q == wanted),
        GuestNeed::Playing => snapshot
            .current_item_id
            .as_deref()
            .and_then(pharos_jellyfin_api::dto::parse_item_id)
            .is_some_and(|q| q == wanted),
    };
    if allowed {
        Ok(())
    } else {
        Err(ItemRefusal::NotQueued)
    }
}

/// Ends every pass that should no longer work: unredeemed past its window,
/// redeemed past its evening, or for a group that has ended; and deletes
/// week-old rows. What the sweeper runs each minute; returns how many passes
/// it ended.
pub async fn sweep(state: &AppState) -> usize {
    let now = unix_now();
    let passes = match state.stores.unrevoked_guest_passes().await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(error = %e, "guest pass sweep: store unavailable");
            return 0;
        }
    };
    let mut ended = 0;
    let mut groups: HashMap<String, bool> = HashMap::new();
    for pass in passes {
        let expired = match pass.redeemed_at {
            None => now >= pass.expires_at,
            Some(at) => now >= at.saturating_add(REDEEMED_TTL_SECS),
        };
        if expired {
            ended += usize::from(end(state, &pass, Ending::Expired, "its time ran out").await);
            continue;
        }
        let gone = match groups.get(&pass.group_id) {
            Some(gone) => *gone,
            None => {
                let gone = matches!(group_now(state, &pass.group_id).await, GroupNow::Gone);
                groups.insert(pass.group_id.clone(), gone);
                gone
            }
        };
        if gone {
            ended += usize::from(end(state, &pass, Ending::GroupEnded, "group ended").await);
        }
    }
    match state
        .stores
        .prune_guest_passes(now - PRUNE_AFTER_SECS)
        .await
    {
        Ok(n) if n > 0 => tracing::info!(pruned = n, "guest pass sweep: old rows deleted"),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "guest pass sweep: prune failed"),
    }
    ended
}

/// Ends the passes of `group_id` if that group has ended. Run on each
/// listing change, so a dissolved group's guests go within moments.
pub async fn end_group_if_gone(state: &AppState, group_id: &str) -> usize {
    if !matches!(group_now(state, group_id).await, GroupNow::Gone) {
        return 0;
    }
    let passes = match state.stores.guest_passes_for_group(group_id).await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(group_id, error = %e, "guest pass: could not read the ended group's passes");
            return 0;
        }
    };
    let mut ended = 0;
    for pass in passes {
        ended += usize::from(end(state, &pass, Ending::GroupEnded, "group ended").await);
    }
    ended
}

/// Starts the task that ends passes: on every group listing change (a group
/// ending is one) and every [`SWEEP_EVERY`]. Call once the group machinery is
/// installed.
pub fn spawn_sweeper(state: actix_web::web::Data<AppState>) {
    let Some(deps) = state.sync.get() else {
        tracing::warn!("guest pass sweeper not started: syncplay not running");
        return;
    };
    let mut listing = deps.registry.subscribe_listing();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(SWEEP_EVERY);
        loop {
            tokio::select! {
                changed = listing.recv() => match changed {
                    Ok(gid) => {
                        // The actor announces its end before its handle closes.
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        end_group_if_gone(&state, &gid.to_string()).await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        sweep(&state).await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
                _ = tick.tick() => {
                    sweep(&state).await;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn outcome_labels_are_distinct_and_cover_the_adr() {
        let labels: std::collections::HashSet<_> = Outcome::ALL.iter().map(|o| o.label()).collect();
        assert_eq!(labels.len(), Outcome::ALL.len());
        for adr in [
            "minted",
            "redeemed",
            "refused_limit",
            "refused_secret",
            "refused_locked",
            "refused_expired",
            "refused_used",
            "revoked",
            "expired",
            "group_ended",
        ] {
            assert!(labels.contains(adr), "{adr}");
        }
    }

    #[test]
    fn names_are_one_to_32_printable_characters() {
        assert_eq!(clean_name("  Sam  ").unwrap(), "Sam");
        assert!(clean_name("").is_err());
        assert!(clean_name("   ").is_err());
        assert!(clean_name(&"x".repeat(33)).is_err());
        assert!(clean_name(&"é".repeat(32)).is_ok());
        assert!(clean_name("Sam\u{0007}").is_err());
        assert!(clean_name("ali\u{202E}").is_err(), "a direction override");
        assert!(clean_name("a\u{200B}li").is_err(), "a zero-width space");
    }

    #[test]
    fn a_name_may_not_match_a_member_or_their_label() {
        let members = ["ali", "Sam (guest)"];
        assert!(name_taken("ALI", members));
        assert!(name_taken("sam", members), "another guest's name");
        assert!(!name_taken("Robin", members));
    }

    #[test]
    fn the_secret_is_256_bits_and_stored_only_hashed() {
        let s = new_secret().unwrap();
        assert_eq!(s.len(), 64);
        assert!(s.bytes().all(|b| b.is_ascii_hexdigit()));
        let h = hash_secret(&s);
        assert_eq!(h.len(), 64);
        assert_ne!(h, s);
        assert!(same(&h, &hash_secret(&s)));
        assert!(!same(&h, &hash_secret("other")));
    }

    #[test]
    fn a_throttle_allows_max_per_window_then_says_how_long() {
        let t = WindowThrottle::new(2, Duration::from_secs(60));
        let t0 = Instant::now();
        assert!(t.take(&1, t0).is_ok());
        assert!(t.take(&1, t0).is_ok());
        let wait = t.take(&1, t0 + Duration::from_secs(10)).unwrap_err();
        assert_eq!(wait, 50);
        assert!(t.take(&2, t0).is_ok(), "keys are separate");
        assert!(t.take(&1, t0 + Duration::from_secs(61)).is_ok());
    }

    #[test]
    fn the_guest_member_id_is_the_hub_id_of_its_key() {
        let minter = UserId::new();
        let pass = GuestPassId::new();
        assert_eq!(
            guest_member_id(minter, pass),
            pharos_sync::hub::member_id_for_device(&format!(
                "{}:pharos-guest-{pass}",
                minter.0.simple()
            ))
            .to_string()
        );
    }
}
