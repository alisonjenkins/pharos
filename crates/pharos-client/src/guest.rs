//! The guest page's side of a guest pass (spec 051 FR-902, ADR-0173).
//!
//! The link a member shares is `/ui/guest#<id>.<secret>`. The page reads the
//! fragment (which the browser never sends), POSTs it as JSON to
//! [`REDEEM_PATH`] with [`GuestLink::redeem_body`], and gets back
//! `{"token", "passId", "groupId", "name", "expiresAtMs"}`. It then opens a
//! native session with `Bootstrap.resume(token)`, and on it
//! `NativeGroup::join(call, groupId, ..)`: a guest session serves `me` (the
//! guest's label) and its own group's join, clock and membership, nothing
//! else. Media is fetched over the Jellyfin routes with the same token
//! (`PlaybackInfo`, streams, images) for items in the group's queue only.
//!
//! Refusals: 401 wrong or unknown pass, 403 locked / switched off / not
//! usable, 409 already used, 410 expired or the group ended, 429 with
//! `Retry-After` when throttled, 503 retry.

/// Where the guest page POSTs the link's fragment.
pub const REDEEM_PATH: &str = "/pharos/guest/redeem";

/// What the guest page opens on a session resumed with a guest token: its
/// `Group`, and nothing else. A guest session refuses every other capability
/// (ADR-0173 T4) and counts each refusal in
/// `pharos_token_scope_refused_total{scope="guest"}` with a warning, so
/// [`NativeApi::new`](crate::api::NativeApi::new), which asks for the
/// library, playback, prefs, telemetry and user data up front, would log
/// five refusals on every guest page load and bury a real probe among them.
pub fn guest_group(
    session: &pharos_api::pharos_capnp::session::Client,
) -> crate::group::NativeGroup {
    crate::group::NativeGroup::new(session)
}

/// The two halves of a guest link's fragment.
#[derive(Clone, PartialEq, Eq)]
pub struct GuestLink {
    pub id: String,
    secret: String,
}

impl std::fmt::Debug for GuestLink {
    /// Never the secret: a debug print of the link must not leak it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuestLink")
            .field("id", &self.id)
            .field("secret", &"<redacted>")
            .finish()
    }
}

impl GuestLink {
    /// `fragment` (with or without its leading `#`) as a guest link: a
    /// 32-hex-digit id, a dot, a 64-hex-digit secret. `None` otherwise.
    pub fn parse(fragment: &str) -> Option<Self> {
        let fragment = fragment.strip_prefix('#').unwrap_or(fragment).trim();
        let (id, secret) = fragment.split_once('.')?;
        let hex = |s: &str, len: usize| s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit());
        (hex(id, 32) && hex(secret, 64)).then(|| Self {
            id: id.to_ascii_lowercase(),
            secret: secret.to_ascii_lowercase(),
        })
    }

    /// The JSON body for [`REDEEM_PATH`]. Both halves are hex, so nothing
    /// needs escaping.
    pub fn redeem_body(&self) -> String {
        format!(r#"{{"id":"{}","secret":"{}"}}"#, self.id, self.secret)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn a_fragment_parses_into_id_and_secret_and_debug_hides_the_secret() {
        let id = "0123456789abcdef0123456789abcdef";
        let secret = "ab".repeat(32);
        let link = GuestLink::parse(&format!("#{id}.{secret}")).unwrap();
        assert_eq!(link.id, id);
        assert_eq!(
            link.redeem_body(),
            format!(r#"{{"id":"{id}","secret":"{secret}"}}"#)
        );
        assert!(!format!("{link:?}").contains(&secret));
        assert!(GuestLink::parse(&format!("{id}.{}", "ab".repeat(31))).is_none());
        assert!(GuestLink::parse(&format!("{id}{secret}")).is_none());
        assert!(GuestLink::parse(&format!("{id}.{}\"", "a".repeat(63))).is_none());
    }
}
