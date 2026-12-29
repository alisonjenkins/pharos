//! 051 FR-902 — guest passes for watching together (ADR-0173).
//!
//! A pass is good for one group and one evening. Its link is
//! `/ui/guest#<id>.<secret>`: the id is public and picks the row, the secret
//! is 256 random bits stored only as its SHA-256. Redeeming it once issues a
//! token of scope [`crate::TokenScope::Guest`] bound to the pass. Hashing,
//! limits and lifetimes live in the server; this module is the data and the
//! storage boundary.

use crate::{DomainResult, UserId};

/// A pass's public id: what the link, the audit lines and the guest token's
/// scope name it by. Never the secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GuestPassId(pub uuid::Uuid);

impl GuestPassId {
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4())
    }

    /// `s` as an id: 32 hex digits, or the hyphenated form. `None` for
    /// anything else.
    pub fn parse(s: &str) -> Option<Self> {
        if s.len() != 32 && s.len() != 36 {
            return None;
        }
        uuid::Uuid::parse_str(s).ok().map(Self)
    }
}

impl Default for GuestPassId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for GuestPassId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0.simple())
    }
}

/// One stored pass, hash included: what a redeem reads. The secret itself is
/// never stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestPassRecord {
    pub id: GuestPassId,
    /// The SyncPlay group it is good for, as its id's text.
    pub group_id: String,
    /// The member who minted it: the guest's `user` for every visibility
    /// check (ADR-0173 T6).
    pub minter: UserId,
    /// Lowercase hex SHA-256 of the secret.
    pub secret_hash: String,
    /// The guest's chosen name, shown as "<name> (guest)".
    pub name: String,
    /// Unix seconds.
    pub created_at: i64,
    /// Unix seconds after which an unredeemed pass is refused.
    pub expires_at: i64,
    pub redeemed_at: Option<i64>,
    /// The device the one redemption bound the pass to.
    pub device_id: Option<String>,
    /// Wrong secrets presented for this id; the pass locks at the limit.
    pub failed_attempts: i32,
    pub revoked_at: Option<i64>,
    /// Why it was revoked: a stable label (`revoked`, `expired`,
    /// `group_ended`, ...).
    pub revoke_cause: Option<String>,
    /// [`crate::TokenId`] of the per-pass root token the guest's token is a
    /// child of: revoking it ends the guest's token in the same statement.
    pub root_token: String,
}

impl GuestPassRecord {
    /// Not revoked, and either redeemed or still inside its redeem window.
    pub fn is_live(&self, now: i64) -> bool {
        self.revoked_at.is_none() && (self.redeemed_at.is_some() || now < self.expires_at)
    }
}

pub trait GuestPassStore: Send + Sync {
    /// Insert `record`.
    fn insert_guest_pass(
        &self,
        record: GuestPassRecord,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// The row with `id`, whatever its state.
    fn guest_pass(
        &self,
        id: GuestPassId,
    ) -> impl std::future::Future<Output = DomainResult<Option<GuestPassRecord>>> + Send;

    /// Every pass not yet revoked for `group_id`, oldest first.
    fn guest_passes_for_group(
        &self,
        group_id: &str,
    ) -> impl std::future::Future<Output = DomainResult<Vec<GuestPassRecord>>> + Send;

    /// Every pass not yet revoked, oldest first: what the sweeper walks.
    fn unrevoked_guest_passes(
        &self,
    ) -> impl std::future::Future<Output = DomainResult<Vec<GuestPassRecord>>> + Send;

    /// How many passes `minter` minted at or after `since` (unix seconds),
    /// revoked ones included: the hourly minting limit.
    fn count_guest_passes_minted_since(
        &self,
        minter: UserId,
        since: i64,
    ) -> impl std::future::Future<Output = DomainResult<u32>> + Send;

    /// Add one to the pass's wrong-secret count and return the new count;
    /// `None` when there is no such pass.
    fn record_guest_pass_failure(
        &self,
        id: GuestPassId,
    ) -> impl std::future::Future<Output = DomainResult<Option<i32>>> + Send;

    /// Mark the pass redeemed at `at` by `device_id`, only if it is neither
    /// redeemed nor revoked: `Ok(false)` when another redemption won.
    fn redeem_guest_pass(
        &self,
        id: GuestPassId,
        at: i64,
        device_id: &str,
    ) -> impl std::future::Future<Output = DomainResult<bool>> + Send;

    /// Revoke the pass at `at` for `cause`, only if it is not already:
    /// `Ok(false)` when it was.
    fn revoke_guest_pass(
        &self,
        id: GuestPassId,
        at: i64,
        cause: &str,
    ) -> impl std::future::Future<Output = DomainResult<bool>> + Send;

    /// Delete passes created before `before` (unix seconds), whatever their
    /// state: their tokens are long gone. Returns how many.
    fn prune_guest_passes(
        &self,
        before: i64,
    ) -> impl std::future::Future<Output = DomainResult<u64>> + Send;
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn an_id_parses_both_forms_and_prints_the_short_one() {
        let id = GuestPassId::new();
        let short = id.to_string();
        assert_eq!(short.len(), 32);
        assert_eq!(GuestPassId::parse(&short), Some(id));
        assert_eq!(GuestPassId::parse(&id.0.hyphenated().to_string()), Some(id));
        assert_eq!(GuestPassId::parse("nope"), None);
        assert_eq!(GuestPassId::parse(&format!("{short}0")), None);
    }

    #[test]
    fn a_pass_is_live_until_revoked_or_unredeemed_past_its_window() {
        let mut p = GuestPassRecord {
            id: GuestPassId::new(),
            group_id: "g".into(),
            minter: UserId::new(),
            secret_hash: String::new(),
            name: "Sam".into(),
            created_at: 0,
            expires_at: 100,
            redeemed_at: None,
            device_id: None,
            failed_attempts: 0,
            revoked_at: None,
            revoke_cause: None,
            root_token: String::new(),
        };
        assert!(p.is_live(99));
        assert!(!p.is_live(100));
        p.redeemed_at = Some(50);
        assert!(
            p.is_live(1_000),
            "a redeemed pass outlives its redeem window"
        );
        p.revoked_at = Some(60);
        assert!(!p.is_live(61));
    }
}
