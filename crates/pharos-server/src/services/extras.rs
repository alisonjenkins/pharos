//! FR-906 (ADR-0170) — the extras of a film or a show, for its title page.
//!
//! An extra names its owner by folder (V1607). A film's extras are those
//! whose owner is the folder the film's file sits in: one named after the
//! film (`Film (1999)-trailer`) goes to that film, and one that names no film
//! goes to the film only when the folder holds no other. A show's extras are
//! those whose owner is the show's folder.
//!
//! An extra carries no rating or tags of its own, so the parental cap and
//! tag lists are judged on its owner (V1608): a viewer sees an extra exactly
//! when they may see something in its owner's folder.

use crate::state::AppState;
use pharos_core::{
    DomainError, ExtraKind, ExtraOf, MediaFilters, MediaItem, MediaKind, MediaQuery, MediaStore,
    User,
};
use std::path::Path;

/// Why a title page got no extras, or that it got some. Labels are a
/// dashboard contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Listed,
    /// The owner has no extras.
    None,
    /// The id names nothing extras can belong to (a song, an episode, an
    /// extra itself, an unknown id).
    NotAnOwner,
}

impl Outcome {
    pub const ALL: [Outcome; 3] = [Outcome::Listed, Outcome::None, Outcome::NotAnOwner];

    pub const fn label(self) -> &'static str {
        match self {
            Outcome::Listed => "listed",
            Outcome::None => "none",
            Outcome::NotAnOwner => "not_an_owner",
        }
    }
}

/// The owner folder of the film or show `wire_id` names, and for a film the
/// stem its own extras may carry.
async fn owner_of(
    state: &AppState,
    wire_id: &str,
) -> Result<Option<(String, Option<String>)>, DomainError> {
    if let Some(id) = pharos_jellyfin_api::dto::parse_item_id(wire_id) {
        let item = match state.stores.get(id).await {
            Ok(item) => item,
            Err(DomainError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        if item.kind != MediaKind::Movie || item.extra.is_some() {
            return Ok(None);
        }
        let folder = item.path.parent().map(|p| p.to_string_lossy().into_owned());
        let stem = stem_of(&item.path);
        return Ok(folder.map(|f| (f, stem)));
    }
    let wanted = crate::api::jellyfin::items::canonical_wire_id(wire_id).to_ascii_lowercase();
    let all = state.list_items_cached().await?;
    Ok(all
        .iter()
        .filter(|i| i.kind == MediaKind::Episode)
        .filter_map(|i| i.series.as_ref())
        .find(|s| {
            pharos_jellyfin_api::dto::series_id_for_key(s.identity_folder(), &s.series_name)
                .eq_ignore_ascii_case(&wanted)
        })
        .and_then(|s| s.series_folder.clone())
        .map(|f| (f, None)))
}

fn stem_of(path: &Path) -> Option<String> {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.trim().to_lowercase())
}

/// The extras of `wire_id` that `user` may see, trailers first, then by
/// kind and title. The caller has already checked the owner itself.
pub async fn extras_of(
    state: &AppState,
    user: &User,
    wire_id: &str,
) -> Result<Vec<MediaItem>, DomainError> {
    let Some((folder, film_stem)) = owner_of(state, wire_id).await? else {
        record(wire_id, Outcome::NotAnOwner, 0);
        return Ok(Vec::new());
    };
    let mut mq = MediaQuery {
        filters: MediaFilters {
            extras_of: Some(folder.clone()),
            ..MediaFilters::default()
        },
        ..MediaQuery::default()
    };
    crate::api::jellyfin::items::apply_policy_scope(&mut mq, &user.policy, &state.parental_ratings);
    // V1608: the owner passed the cap and the tag lists; its extras carry
    // neither, so only the library scope applies to them. An extra marked to
    // be read again may still name this owner after a move away from it, so
    // a restricted viewer (any policy that hides something, a library-only
    // one included) is not shown one until its re-probe lands (V1607), as a
    // direct read of it is refused.
    mq.filters.extras_settled = !crate::services::library::hides_nothing(&user.policy);
    mq.parental = None;
    mq.tag_scope = None;
    let (mut extras, _) = state.stores.query(&mq).await?;

    if let Some(stem) = film_stem {
        let stems = film_stems_in(state, &folder).await?;
        extras.retain(|e| belongs_to_film(e.extra.as_ref(), &stem, &stems));
    } else if !crate::services::library::hides_nothing(&user.policy) {
        // A show's page: the caller saw the show, not every film beside it.
        // An extra named after a film in the folder is that film's, and is
        // listed only when the viewer may see the film (the precedence a
        // direct read of it gives the named film).
        let stems = film_stems_in(state, &folder).await?;
        let mut kept = Vec::with_capacity(extras.len());
        for e in extras {
            let named = e
                .extra
                .as_ref()
                .filter(|x| x.owner_stem.as_ref().is_some_and(|o| stems.contains(o)));
            let shown = match named {
                Some(extra) => owner_visible(state, user, extra).await?,
                None => true,
            };
            if shown {
                kept.push(e);
            }
        }
        extras = kept;
    }
    extras.sort_by(|a, b| {
        let rank = |i: &MediaItem| {
            i.extra
                .as_ref()
                .and_then(|x| ExtraKind::ALL.iter().position(|k| *k == x.kind))
                .unwrap_or(usize::MAX)
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
            .then(a.id.cmp(&b.id))
    });
    let outcome = if extras.is_empty() {
        Outcome::None
    } else {
        Outcome::Listed
    };
    record(wire_id, outcome, extras.len());
    Ok(extras)
}

fn record(wire_id: &str, outcome: Outcome, count: usize) {
    metrics::counter!("pharos_extras_listed_total", "outcome" => outcome.label()).increment(1);
    tracing::debug!(
        owner = wire_id,
        outcome = outcome.label(),
        count,
        "extras listed for a title page"
    );
}

/// The stems of the films (not extras) whose file sits directly in `folder`.
async fn film_stems_in(state: &AppState, folder: &str) -> Result<Vec<String>, DomainError> {
    let mq = MediaQuery {
        kinds: vec![MediaKind::Movie],
        filters: MediaFilters {
            path_prefix: Some(folder.to_string()),
            ..MediaFilters::default()
        },
        ..MediaQuery::default()
    };
    let (films, _) = state.stores.query(&mq).await?;
    Ok(films
        .iter()
        .filter(|f| f.path.parent().map(|p| p.to_string_lossy()) == Some(folder.into()))
        .filter_map(|f| stem_of(&f.path))
        .collect())
}

/// Whether an extra in a film's folder is that film's: named after it, or
/// naming no film in the folder while the folder holds only this one.
fn belongs_to_film(extra: Option<&ExtraOf>, stem: &str, stems: &[String]) -> bool {
    let Some(extra) = extra else {
        return false;
    };
    match extra.owner_stem.as_deref() {
        Some(owner) if owner == stem => true,
        Some(owner) if stems.iter().any(|s| s == owner) => false,
        _ => stems.len() <= 1,
    }
}

/// V1608 — whether `user` may see the extra `extra`: the film it is named
/// after is visible to them, or, for an extra naming no film here, something
/// in its owner's folder is. A store error is the caller's to answer as
/// "unavailable", never as "hidden": a hidden answer is final to a client
/// (the pending progress of an extra would be dropped, not retried).
pub async fn owner_visible(
    state: &AppState,
    user: &User,
    extra: &ExtraOf,
) -> Result<bool, DomainError> {
    owner_visible_inner(state, user, extra)
        .await
        .inspect_err(|e| {
            tracing::warn!(error = %e, owner = %extra.owner_folder, "extras: owner check failed");
        })
}

async fn owner_visible_inner(
    state: &AppState,
    user: &User,
    extra: &ExtraOf,
) -> Result<bool, DomainError> {
    let under = |scoped: bool| {
        let mut mq = MediaQuery {
            filters: MediaFilters {
                path_prefix: Some(extra.owner_folder.clone()),
                ..MediaFilters::default()
            },
            ..MediaQuery::default()
        };
        if scoped {
            crate::api::jellyfin::items::apply_policy_scope(
                &mut mq,
                &user.policy,
                &state.parental_ratings,
            );
        }
        mq
    };
    let (visible, _) = state.stores.query(&under(true)).await?;
    if let Some(stem) = &extra.owner_stem {
        let named = |i: &MediaItem| {
            i.kind == MediaKind::Movie
                && stem_of(&i.path).as_deref() == Some(stem.as_str())
                && i.path.parent().map(|p| p.to_string_lossy())
                    == Some(extra.owner_folder.as_str().into())
        };
        let (all, _) = state.stores.query(&under(false)).await?;
        if all.iter().any(named) {
            return Ok(visible.iter().any(named));
        }
    }
    Ok(!visible.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_labels_are_distinct_and_stable() {
        let labels: Vec<_> = Outcome::ALL.iter().map(|o| o.label()).collect();
        assert_eq!(labels, ["listed", "none", "not_an_owner"]);
    }

    #[test]
    fn a_folders_extras_go_to_the_film_they_name() {
        let extra = |stem: Option<&str>| ExtraOf {
            kind: ExtraKind::Trailer,
            owner_folder: "/m".into(),
            owner_stem: stem.map(str::to_string),
        };
        let one = ["film ab (1999)".to_string()];
        let two = ["film ab (1999)".to_string(), "film cd (2001)".to_string()];
        let mine = extra(Some("film ab (1999)"));
        let theirs = extra(Some("film cd (2001)"));
        let unnamed = extra(None);
        let named_other = extra(Some("making of"));
        let me = "film ab (1999)";
        assert!(belongs_to_film(Some(&mine), me, &two));
        assert!(!belongs_to_film(Some(&theirs), me, &two));
        assert!(belongs_to_film(Some(&unnamed), me, &one));
        assert!(!belongs_to_film(Some(&unnamed), me, &two), "ambiguous");
        assert!(belongs_to_film(Some(&named_other), me, &one));
        assert!(!belongs_to_film(None, me, &one));
    }
}
