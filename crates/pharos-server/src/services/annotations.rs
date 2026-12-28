//! A user's bookmarks, highlights and notes on books and audiobook tracks
//! (spec 051 FR-504, FR-505, FR-905; V1587). Every call is the caller's own:
//! the store scopes each statement by user, so an id another user holds reads
//! as not found.
//!
//! Two surfaces call it: the native `UserData` methods and, for the Kobo
//! (which speaks only Jellyfin REST), `/Users/{userId}/Items/{itemId}/Annotations`
//! (V1589). Both go through these functions, so the limits, the owner scope,
//! the counter and the log line are one.
//!
//! Signal: `pharos_annotation_total{kind,action,outcome}` and one
//! `annotation:` log line per call, success or not, naming the user, item,
//! kind, action, outcome, the surface it came in on and the reason with its
//! value. The surface is a log field, not a label: the counter's labels are
//! V1587's dashboard contract.

use pharos_core::{
    AddedAnnotation, Annotation, AnnotationKind, AnnotationStore, DomainError, MediaItem,
    MediaKind, MediaStore, NewAnnotation, User,
};

use crate::services::library::DetailError;
use crate::state::AppState;

/// The longest locator or end locator stored, in bytes.
pub const MAX_LOCATOR_BYTES: usize = 1024;
/// The longest highlighted quote stored, in bytes.
pub const MAX_QUOTE_BYTES: usize = 1024;
/// The longest note stored, in bytes.
pub const MAX_NOTE_BYTES: usize = 4096;
/// The most annotations one user keeps on one item.
pub const MAX_PER_ITEM: u32 = pharos_core::ANNOTATIONS_PER_ITEM;

/// The `action` label of `pharos_annotation_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    List,
    Add,
    Edit,
    Remove,
}

impl Action {
    pub const ALL: [Self; 4] = [Self::List, Self::Add, Self::Edit, Self::Remove];

    pub fn label(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Add => "add",
            Self::Edit => "edit",
            Self::Remove => "remove",
        }
    }
}

/// The `outcome` label of `pharos_annotation_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    Refused,
    NotFound,
    Failed,
}

impl Outcome {
    pub const ALL: [Self; 4] = [Self::Ok, Self::Refused, Self::NotFound, Self::Failed];

    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Refused => "refused",
            Self::NotFound => "not_found",
            Self::Failed => "failed",
        }
    }
}

/// The API a call came in on: the `surface` field of the `annotation:` line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// The native `UserData` methods.
    Rpc,
    /// The Jellyfin-style REST routes the Kobo uses (V1589).
    Rest,
}

impl Surface {
    pub const ALL: [Self; 2] = [Self::Rpc, Self::Rest];

    pub fn label(self) -> &'static str {
        match self {
            Self::Rpc => "rpc",
            Self::Rest => "rest",
        }
    }
}

/// The `kind` label of `pharos_annotation_total`: the annotation's kind, or
/// `none` where the call has none (a listing, an id not found).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KindLabel(pub Option<AnnotationKind>);

impl KindLabel {
    pub const ALL: [Self; 4] = [
        Self(None),
        Self(Some(AnnotationKind::Bookmark)),
        Self(Some(AnnotationKind::Highlight)),
        Self(Some(AnnotationKind::Note)),
    ];

    pub fn label(self) -> &'static str {
        self.0.map_or("none", AnnotationKind::as_str)
    }
}

/// Where an annotation sits, as the caller sent it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// A book reader's opaque locator.
    Locator(String),
    /// A time in an audiobook track, in milliseconds.
    Time(u64),
}

/// An annotation to add, as the caller sent it. Empty text means none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft {
    pub kind: AnnotationKind,
    pub place: Place,
    pub end_locator: String,
    pub quote: String,
    pub note: String,
}

/// Why an annotation call answered nothing.
#[derive(Debug)]
pub enum AnnotationError {
    /// The item is hidden from the caller, gone, or the store failed reading it.
    Item(DetailError),
    /// The caller holds no annotation by this id.
    NotFound {
        id: u64,
    },
    /// The caller holds annotation `id`, but on another item than the one
    /// the request named (a REST path names both).
    NotOnItem {
        id: u64,
        item: u64,
    },
    /// An argument is unusable; `field` names it on the wire.
    Invalid {
        field: &'static str,
        reason: String,
    },
    /// A text is over its size: `name` is the wire limit name.
    TooLarge {
        name: &'static str,
        value: u64,
        max: u64,
    },
    /// The caller already holds `held` on the item.
    Full {
        held: u64,
    },
    /// The edit named the time the annotation was last changed, and it has
    /// been changed since (by another reader): nothing is written (V1589).
    Changed {
        id: u64,
        expected_ms: i64,
        updated_at_ms: i64,
    },
    Store(DomainError),
}

impl AnnotationError {
    fn outcome(&self) -> Outcome {
        match self {
            Self::Item(DetailError::Hidden(crate::services::access::ItemHidden::Unavailable(
                _,
            )))
            | Self::Item(DetailError::Store(_))
            | Self::Store(_) => Outcome::Failed,
            Self::Item(_) | Self::NotFound { .. } | Self::NotOnItem { .. } => Outcome::NotFound,
            Self::Invalid { .. }
            | Self::TooLarge { .. }
            | Self::Full { .. }
            | Self::Changed { .. } => Outcome::Refused,
        }
    }

    /// The cause with its value, for the log line.
    fn reason(&self) -> String {
        match self {
            Self::Item(DetailError::Hidden(hidden)) => format!("item hidden: {}", hidden.label()),
            Self::Item(DetailError::NotFound) => "item not found".to_owned(),
            Self::Item(DetailError::Store(e)) | Self::Store(e) => format!("store: {e}"),
            Self::NotFound { id } => format!("annotation {id} not held by this user"),
            Self::NotOnItem { id, item } => {
                format!("annotation {id} not held by this user on item {item}")
            }
            Self::Invalid { reason, .. } => reason.clone(),
            Self::TooLarge { name, value, max } => format!("{name} is {value}, at most {max}"),
            Self::Full { held } => {
                format!("annotations_per_item is {held}, at most {MAX_PER_ITEM}")
            }
            Self::Changed {
                id,
                expected_ms,
                updated_at_ms,
            } => format!(
                "annotation {id} was changed at {updated_at_ms}, not {expected_ms} as the edit expected"
            ),
        }
    }
}

/// Counts and logs one call. Every path of every call ends here once.
fn record(
    surface: Surface,
    user: &User,
    item: Option<u64>,
    kind: KindLabel,
    action: Action,
    outcome: Outcome,
    reason: &str,
) {
    metrics::counter!(
        "pharos_annotation_total",
        "kind" => kind.label(),
        "action" => action.label(),
        "outcome" => outcome.label(),
    )
    .increment(1);
    let item = item.map_or_else(|| "none".to_owned(), |id| id.to_string());
    if outcome == Outcome::Failed {
        tracing::warn!(
            user.id = %user.id.0,
            media.id = %item,
            kind = kind.label(),
            action = action.label(),
            outcome = outcome.label(),
            surface = surface.label(),
            reason,
            "annotation: {} {}",
            action.label(),
            outcome.label()
        );
    } else {
        tracing::info!(
            user.id = %user.id.0,
            media.id = %item,
            kind = kind.label(),
            action = action.label(),
            outcome = outcome.label(),
            surface = surface.label(),
            reason,
            "annotation: {} {}",
            action.label(),
            outcome.label()
        );
    }
}

fn record_err(
    surface: Surface,
    user: &User,
    item: Option<u64>,
    kind: Option<AnnotationKind>,
    action: Action,
    e: &AnnotationError,
) {
    record(
        surface,
        user,
        item,
        KindLabel(kind),
        action,
        e.outcome(),
        &e.reason(),
    );
}

fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// What an item takes an annotation on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Book,
    AudiobookTrack,
}

/// The item `id`, if `user` may see it and it takes annotations.
async fn target(
    state: &AppState,
    user: &User,
    id: u64,
) -> Result<(MediaItem, Target), AnnotationError> {
    crate::services::access::check_item(state, user, id, "annotation")
        .await
        .map_err(|h| AnnotationError::Item(DetailError::Hidden(h)))?;
    let item = state.stores.get(id).await.map_err(|e| {
        AnnotationError::Item(match e {
            DomainError::NotFound(_) => DetailError::NotFound,
            other => DetailError::Store(other),
        })
    })?;
    let target = match (&item.kind, item.book.as_ref()) {
        (MediaKind::Book, Some(book)) if book.format.readable_by_client() => Target::Book,
        _ if state.is_audiobook(&item) => Target::AudiobookTrack,
        (kind, book) => {
            return Err(AnnotationError::Invalid {
                field: "id",
                reason: format!(
                    "item {id} is a {kind:?} (book format {:?}), not a readable book or an audiobook track",
                    book.map(|b| b.format)
                ),
            })
        }
    };
    Ok((item, target))
}

fn optional(s: String) -> Option<String> {
    (!s.is_empty()).then_some(s)
}

fn check_size(name: &'static str, s: &str, max: usize) -> Result<(), AnnotationError> {
    if s.len() > max {
        return Err(AnnotationError::TooLarge {
            name,
            value: s.len() as u64,
            max: max as u64,
        });
    }
    Ok(())
}

/// Checks `draft` against what `target` takes and the size limits.
fn validate(id: u64, target: Target, draft: Draft) -> Result<NewAnnotation, AnnotationError> {
    let invalid = |field, reason: String| AnnotationError::Invalid { field, reason };
    let kind = draft.kind;
    let (locator, position_ms) = match (target, draft.place) {
        (Target::Book, Place::Locator(l)) => (l, None),
        (Target::AudiobookTrack, Place::Time(ms)) => (String::new(), Some(ms)),
        (Target::Book, Place::Time(ms)) => {
            return Err(invalid(
                "place",
                format!("item {id} is a book: a time ({ms} ms) is no place in it"),
            ))
        }
        (Target::AudiobookTrack, Place::Locator(l)) => {
            return Err(invalid(
                "place",
                format!(
                    "item {id} is an audiobook track: a locator ({} bytes) is no place in it",
                    l.len()
                ),
            ))
        }
    };
    if target == Target::AudiobookTrack && kind != AnnotationKind::Bookmark {
        return Err(invalid(
            "kind",
            format!(
                "item {id} is an audiobook track, which takes bookmarks, not a {}",
                kind.as_str()
            ),
        ));
    }
    if target == Target::Book && locator.is_empty() {
        return Err(invalid("locator", "the locator is empty".to_owned()));
    }
    check_size("locator_bytes", &locator, MAX_LOCATOR_BYTES)?;
    check_size("end_locator_bytes", &draft.end_locator, MAX_LOCATOR_BYTES)?;
    check_size("quote_bytes", &draft.quote, MAX_QUOTE_BYTES)?;
    check_size("note_bytes", &draft.note, MAX_NOTE_BYTES)?;
    if kind == AnnotationKind::Highlight && draft.end_locator.is_empty() {
        return Err(invalid(
            "endLocator",
            "a highlight's end locator is empty".to_owned(),
        ));
    }
    if kind == AnnotationKind::Note && draft.note.is_empty() {
        return Err(invalid("note", "a note's text is empty".to_owned()));
    }
    Ok(NewAnnotation {
        kind,
        locator,
        position_ms,
        end_locator: optional(draft.end_locator),
        quote: optional(draft.quote),
        note: optional(draft.note),
    })
}

/// Refuses a call naming a series, season or album the server groups, which
/// is never a book or an audiobook track (a track is its own item).
pub fn refuse_group(
    surface: Surface,
    user: &User,
    shown: &str,
    kind: Option<AnnotationKind>,
    action: Action,
) -> AnnotationError {
    let e = AnnotationError::Invalid {
        field: "id",
        reason: format!("item {shown} is a group, not a readable book or an audiobook track"),
    };
    record_err(surface, user, None, kind, action, &e);
    e
}

/// Refuses a call whose request could not be read (a REST body that is not
/// the shape asked for), counted and logged as every other refusal is.
pub fn refuse_request(
    surface: Surface,
    user: &User,
    item: Option<u64>,
    action: Action,
    field: &'static str,
    reason: String,
) -> AnnotationError {
    let e = AnnotationError::Invalid { field, reason };
    record_err(surface, user, item, None, action, &e);
    e
}

/// `user`'s annotations on item `id`, oldest first.
pub async fn list(
    surface: Surface,
    state: &AppState,
    user: &User,
    id: u64,
) -> Result<Vec<Annotation>, AnnotationError> {
    let listed = async {
        target(state, user, id).await?;
        state
            .stores
            .annotations(user.id, id)
            .await
            .map_err(AnnotationError::Store)
    }
    .await;
    match &listed {
        Ok(found) => record(
            surface,
            user,
            Some(id),
            KindLabel(None),
            Action::List,
            Outcome::Ok,
            &format!("listed {}", found.len()),
        ),
        Err(e) => record_err(surface, user, Some(id), None, Action::List, e),
    }
    listed
}

/// Adds `draft` to item `id` for `user`; see the schema's `addAnnotation`.
pub async fn add(
    surface: Surface,
    state: &AppState,
    user: &User,
    id: u64,
    draft: Draft,
) -> Result<Annotation, AnnotationError> {
    let kind = draft.kind;
    let added = async {
        let (_, target) = target(state, user, id).await?;
        let new = validate(id, target, draft)?;
        // One add per (user, item) at a time within this process; across
        // replicas the store holds the cap (postgres takes an advisory lock
        // on the user and item around the count and the insert).
        let _held = state.user_data_writes.lock(user.id, id).await;
        match state
            .stores
            .add_annotation(user.id, id, new, now_ms(), MAX_PER_ITEM)
            .await
            .map_err(|e| match e {
                // Gone while the add waited (a scan retiring a copy, V1587).
                DomainError::NotFound(_) => AnnotationError::Item(DetailError::NotFound),
                other => AnnotationError::Store(other),
            })? {
            AddedAnnotation::Added(a) => Ok(a),
            AddedAnnotation::Full { held } => Err(AnnotationError::Full { held }),
        }
    }
    .await;
    match &added {
        Ok(a) => record(
            surface,
            user,
            Some(id),
            KindLabel(Some(kind)),
            Action::Add,
            Outcome::Ok,
            &format!("stored annotation {}", a.id),
        ),
        Err(e) => record_err(surface, user, Some(id), Some(kind), Action::Add, e),
    }
    added
}

/// Replaces the note on `user`'s annotation `annotation_id`; empty clears it.
/// `on_item`, when the request named one, must be the annotation's item.
pub async fn edit_note(
    surface: Surface,
    state: &AppState,
    user: &User,
    annotation_id: u64,
    on_item: Option<u64>,
    note: &str,
    if_updated_at_ms: Option<i64>,
) -> Result<Annotation, AnnotationError> {
    let mut seen: Option<Annotation> = None;
    let edited = async {
        let held = held_on(state, user, annotation_id, on_item, &mut seen).await?;
        check_size("note_bytes", note, MAX_NOTE_BYTES)?;
        if held.kind == AnnotationKind::Note && note.is_empty() {
            return Err(AnnotationError::Invalid {
                field: "note",
                reason: format!("annotation {annotation_id} is a note: its text cannot be emptied"),
            });
        }
        let written = state
            .stores
            .edit_annotation_note(
                user.id,
                annotation_id,
                optional(note.to_owned()),
                now_ms(),
                if_updated_at_ms,
            )
            .await
            .map_err(AnnotationError::Store)?;
        match (written, if_updated_at_ms) {
            (Some(a), _) => Ok(a),
            // Not written: gone, or changed since the time the edit named.
            (None, Some(expected_ms)) => match state
                .stores
                .annotation(user.id, annotation_id)
                .await
                .map_err(AnnotationError::Store)?
            {
                Some(now) => Err(AnnotationError::Changed {
                    id: annotation_id,
                    expected_ms,
                    updated_at_ms: now.updated_at_ms,
                }),
                None => Err(AnnotationError::NotFound { id: annotation_id }),
            },
            (None, None) => Err(AnnotationError::NotFound { id: annotation_id }),
        }
    }
    .await;
    let (item, kind) = seen
        .as_ref()
        .map_or((None, None), |a| (Some(a.item), Some(a.kind)));
    match &edited {
        Ok(_) => record(
            surface,
            user,
            item,
            KindLabel(kind),
            Action::Edit,
            Outcome::Ok,
            &format!("annotation {annotation_id} note is {} bytes", note.len()),
        ),
        Err(e) => record_err(surface, user, item, kind, Action::Edit, e),
    }
    edited
}

/// `user`'s annotation `annotation_id`, which must be on `on_item` when the
/// request named an item. `seen` keeps it once read, so a refusal after that
/// is counted under its item and kind.
async fn held_on(
    state: &AppState,
    user: &User,
    annotation_id: u64,
    on_item: Option<u64>,
    seen: &mut Option<Annotation>,
) -> Result<Annotation, AnnotationError> {
    let held = state
        .stores
        .annotation(user.id, annotation_id)
        .await
        .map_err(AnnotationError::Store)?
        .ok_or(AnnotationError::NotFound { id: annotation_id })?;
    let held = seen.insert(held).clone();
    if let Some(item) = on_item.filter(|item| *item != held.item) {
        return Err(AnnotationError::NotOnItem {
            id: annotation_id,
            item,
        });
    }
    // V187: the item must still be one `user` may see. A user whose access
    // was taken away since they marked it can neither change nor remove the
    // mark, as they can no longer list it.
    crate::services::access::check_item(state, user, held.item, "annotation")
        .await
        .map_err(|h| AnnotationError::Item(DetailError::Hidden(h)))?;
    Ok(held)
}

/// Removes `user`'s annotation `annotation_id`. `on_item`, when the request
/// named one, must be the annotation's item.
pub async fn remove(
    surface: Surface,
    state: &AppState,
    user: &User,
    annotation_id: u64,
    on_item: Option<u64>,
) -> Result<Annotation, AnnotationError> {
    let mut seen: Option<Annotation> = None;
    let removed = async {
        held_on(state, user, annotation_id, on_item, &mut seen).await?;
        state
            .stores
            .remove_annotation(user.id, annotation_id)
            .await
            .map_err(AnnotationError::Store)?
            .ok_or(AnnotationError::NotFound { id: annotation_id })
    }
    .await;
    match &removed {
        Ok(a) => record(
            surface,
            user,
            Some(a.item),
            KindLabel(Some(a.kind)),
            Action::Remove,
            Outcome::Ok,
            &format!("removed annotation {annotation_id}"),
        ),
        Err(e) => {
            let (item, kind) = seen
                .as_ref()
                .map_or((on_item, None), |a| (Some(a.item), Some(a.kind)));
            record_err(surface, user, item, kind, Action::Remove, e);
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn distinct(labels: &[&str]) -> bool {
        let set: std::collections::BTreeSet<_> = labels.iter().collect();
        set.len() == labels.len()
    }

    /// The labels are a dashboard contract: distinct, and these strings.
    #[test]
    fn annotation_labels_are_distinct_and_stable() {
        let actions: Vec<_> = Action::ALL.iter().map(|a| a.label()).collect();
        let outcomes: Vec<_> = Outcome::ALL.iter().map(|o| o.label()).collect();
        let kinds: Vec<_> = KindLabel::ALL.iter().map(|k| k.label()).collect();
        let surfaces: Vec<_> = Surface::ALL.iter().map(|s| s.label()).collect();
        assert!(distinct(&actions) && distinct(&outcomes) && distinct(&kinds));
        assert!(distinct(&surfaces));
        assert_eq!(surfaces, ["rpc", "rest"]);
        assert_eq!(actions, ["list", "add", "edit", "remove"]);
        assert_eq!(outcomes, ["ok", "refused", "not_found", "failed"]);
        assert_eq!(kinds, ["none", "bookmark", "highlight", "note"]);
    }

    fn draft(kind: AnnotationKind, place: Place) -> Draft {
        Draft {
            kind,
            place,
            end_locator: String::new(),
            quote: String::new(),
            note: String::new(),
        }
    }

    fn field_of(r: Result<NewAnnotation, AnnotationError>) -> String {
        match r {
            Err(AnnotationError::Invalid { field, .. }) => field.to_owned(),
            Err(AnnotationError::TooLarge { name, value, .. }) => format!("{name}={value}"),
            other => format!("{other:?}"),
        }
    }

    #[test]
    fn a_draft_must_fit_its_item_and_the_size_limits() {
        let at = |l: &str| Place::Locator(l.to_owned());
        let book = Target::Book;
        let track = Target::AudiobookTrack;
        assert_eq!(
            field_of(validate(
                1,
                book,
                draft(AnnotationKind::Bookmark, Place::Time(5))
            )),
            "place"
        );
        assert_eq!(
            field_of(validate(1, track, draft(AnnotationKind::Bookmark, at("x")))),
            "place"
        );
        assert_eq!(
            field_of(validate(
                1,
                track,
                draft(AnnotationKind::Note, Place::Time(5))
            )),
            "kind"
        );
        assert_eq!(
            field_of(validate(1, book, draft(AnnotationKind::Bookmark, at("")))),
            "locator"
        );
        assert_eq!(
            field_of(validate(1, book, draft(AnnotationKind::Highlight, at("x")))),
            "endLocator"
        );
        assert_eq!(
            field_of(validate(1, book, draft(AnnotationKind::Note, at("x")))),
            "note"
        );
        let long = |n| "x".repeat(n);
        assert_eq!(
            field_of(validate(
                1,
                book,
                draft(AnnotationKind::Bookmark, at(&long(1025)))
            )),
            "locator_bytes=1025"
        );
        let mut d = draft(AnnotationKind::Highlight, at("x"));
        d.end_locator = long(1024);
        d.quote = long(1025);
        assert_eq!(field_of(validate(1, book, d.clone())), "quote_bytes=1025");
        d.quote = long(1024);
        d.note = long(4097);
        assert_eq!(field_of(validate(1, book, d.clone())), "note_bytes=4097");
        d.note = long(4096);
        let ok = validate(1, book, d).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(ok.position_ms, None);
        let ok = validate(1, track, draft(AnnotationKind::Bookmark, Place::Time(0)))
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            (ok.locator.as_str(), ok.position_ms, ok.note),
            ("", Some(0), None)
        );
    }
}
