//! Flagging a song's lyrics (spec 051 FR-303). A listener says the lyrics
//! are another song's or out of time; the flag is stored for an admin to
//! read and changes nothing about what plays or what the lyrics say
//! (FR-304): nothing here touches the lyrics service or the aligner.
//!
//! Signal: `pharos_lyrics_flag_total{reason,outcome}` and one INFO line
//! `lyrics flag item=… user=… reason=… outcome=…` on every path, the failure
//! ones carrying what went wrong.

use pharos_core::{
    DomainError, LyricsFlagReason, LyricsFlagStore as _, MediaKind, MediaStore as _, User,
};

use crate::services::library::DetailError;
use crate::state::AppState;

/// How one flag call ended: the `outcome` label of `pharos_lyrics_flag_total`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A new flag was stored.
    Stored,
    /// The caller had already flagged this song for this reason.
    Repeat,
    /// The item is missing, hidden from the caller, or not a song.
    Refused,
    /// The store failed.
    Failed,
}

impl Outcome {
    pub const ALL: [Outcome; 4] = [
        Outcome::Stored,
        Outcome::Repeat,
        Outcome::Refused,
        Outcome::Failed,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Outcome::Stored => "stored",
            Outcome::Repeat => "repeat",
            Outcome::Refused => "refused",
            Outcome::Failed => "failed",
        }
    }
}

/// Why a flag was not taken.
#[derive(Debug)]
pub enum FlagError {
    /// The item is missing, hidden, or its lookup failed.
    Item(DetailError),
    /// The item exists and is visible but is not a song; carries its kind.
    NotSong(MediaKind),
    /// Storing the flag failed.
    Store(DomainError),
}

impl FlagError {
    fn outcome(&self) -> Outcome {
        use crate::services::access::ItemHidden;
        match self {
            FlagError::Item(
                DetailError::Store(_) | DetailError::Hidden(ItemHidden::Unavailable(_)),
            )
            | FlagError::Store(_) => Outcome::Failed,
            FlagError::Item(_) | FlagError::NotSong(_) => Outcome::Refused,
        }
    }

    fn detail(&self) -> String {
        match self {
            FlagError::Item(DetailError::NotFound) => "not_found".to_owned(),
            FlagError::Item(DetailError::Hidden(h)) => format!("hidden: {h}"),
            FlagError::Item(DetailError::Store(e)) => format!("item lookup failed: {e}"),
            FlagError::NotSong(kind) => format!("not a song, kind={kind:?}"),
            FlagError::Store(e) => format!("store failed: {e}"),
        }
    }
}

/// Count and log one call's end. Every path goes through here.
fn record(
    item: impl std::fmt::Display,
    user: &User,
    reason: LyricsFlagReason,
    outcome: Outcome,
    detail: &str,
) {
    metrics::counter!(
        "pharos_lyrics_flag_total",
        "reason" => reason.label(),
        "outcome" => outcome.label(),
    )
    .increment(1);
    tracing::info!(
        item = %item,
        user = %user.id.0,
        reason = reason.label(),
        outcome = outcome.label(),
        detail,
        "lyrics flag item={item} user={} reason={} outcome={} {detail}",
        user.id.0,
        reason.label(),
        outcome.label(),
    );
}

/// Count and log a flag on an item with a synthetic id, which is never a
/// song.
pub fn refuse_synthetic(item: &str, user: &User, reason: LyricsFlagReason) {
    record(item, user, reason, Outcome::Refused, "not a stored item");
}

/// Store `user`'s flag on song `id`. `Ok(true)` when a new flag was stored,
/// `Ok(false)` when this user had already flagged it for this reason.
pub async fn flag(
    state: &AppState,
    user: &User,
    id: u64,
    reason: LyricsFlagReason,
    now: i64,
) -> Result<bool, FlagError> {
    let result = try_flag(state, user, id, reason, now).await;
    match &result {
        Ok(true) => record(id, user, reason, Outcome::Stored, ""),
        Ok(false) => record(id, user, reason, Outcome::Repeat, ""),
        Err(e) => record(id, user, reason, e.outcome(), &e.detail()),
    }
    result
}

async fn try_flag(
    state: &AppState,
    user: &User,
    id: u64,
    reason: LyricsFlagReason,
    now: i64,
) -> Result<bool, FlagError> {
    crate::services::access::check_item(state, user, id, "item")
        .await
        .map_err(|h| FlagError::Item(DetailError::Hidden(h)))?;
    let item = state.stores.get(id).await.map_err(|e| match e {
        DomainError::NotFound(_) => FlagError::Item(DetailError::NotFound),
        other => FlagError::Item(DetailError::Store(other)),
    })?;
    if item.kind != MediaKind::Audio {
        return Err(FlagError::NotSong(item.kind));
    }
    state
        .stores
        .flag_lyrics(id, user.id, reason, now)
        .await
        .map_err(FlagError::Store)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn outcome_labels_are_distinct_and_stable() {
        let labels: Vec<_> = Outcome::ALL.iter().map(|o| o.label()).collect();
        assert_eq!(labels, ["stored", "repeat", "refused", "failed"]);
        assert_eq!(labels.iter().collect::<HashSet<_>>().len(), labels.len());
    }

    #[test]
    fn reason_labels_are_distinct_and_stable() {
        let labels: Vec<_> = LyricsFlagReason::ALL.iter().map(|r| r.label()).collect();
        assert_eq!(labels, ["wrong_song", "out_of_time"]);
        for r in LyricsFlagReason::ALL {
            assert_eq!(LyricsFlagReason::from_label(r.label()), Some(r));
        }
        assert_eq!(LyricsFlagReason::from_label("other"), None);
    }
}
