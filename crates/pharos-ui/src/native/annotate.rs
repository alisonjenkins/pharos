//! Bookmarks, highlights and notes (spec 051 FR-504, FR-505, FR-905): the
//! rules the book reader and the audiobook controls share. Ordering, labels,
//! the size caps the server enforces, the offline gate, the log line and the
//! device copy of the last list loaded. Nothing here touches a DOM.
//!
//! Every call logs `pharos: annotation <action> item=… kind=… outcome=…
//! reason=…`, on success and on failure alike, so a query finds both:
//! `{namespace="pharos"} |= "pharos: annotation " |= "outcome=refused"`.
//! A quote or a note is the reader's own text and is never logged.

use std::rc::Rc;

use dioxus::prelude::*;
use pharos_client::api::{
    Annotation, AnnotationKind, AnnotationPlace, ItemRef, NativeApi, NewAnnotation,
};
use pharos_client::ClientError;

use super::app::{call, Ctx};
use super::offline_library::OfflineLibrary;
use super::platform;
use quire::{Locator, PageLocator};
use serde::{Deserialize, Serialize};

/// The server's caps (`services::annotations`): what the UI trims to or
/// refuses before sending, so the server's refusal is the rare case.
pub const MAX_LOCATOR_BYTES: usize = 1024;
pub const MAX_QUOTE_BYTES: usize = 1024;
pub const MAX_NOTE_BYTES: usize = 4096;
pub const MAX_PER_ITEM: usize = 2000;

/// Search results kept for one query; a longer list says it was cut.
pub const SEARCH_CAP: usize = 200;

/// Annotations kept on the device for one item, the first in reading order.
pub const CACHE_CAP: usize = 200;

/// The line under a disabled add while the connection is down.
pub const NEEDS_CONNECTION: &str =
    "Adding needs the connection. These are the ones from the last time they loaded.";

/// The stable `kind=` token, the same as the server's metric label.
pub fn kind_label(kind: AnnotationKind) -> &'static str {
    match kind {
        AnnotationKind::Bookmark => "bookmark",
        AnnotationKind::Highlight => "highlight",
        AnnotationKind::Note => "note",
    }
}

/// What the reader reads for a kind.
pub fn kind_title(kind: AnnotationKind) -> &'static str {
    match kind {
        AnnotationKind::Bookmark => "Bookmark",
        AnnotationKind::Highlight => "Highlight",
        AnnotationKind::Note => "Note",
    }
}

/// What was done, the log line's `<action>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Load,
    Add,
    Edit,
    Remove,
}

impl Action {
    pub const ALL: [Self; 4] = [Self::Load, Self::Add, Self::Edit, Self::Remove];

    pub fn label(self) -> &'static str {
        match self {
            Self::Load => "load",
            Self::Add => "add",
            Self::Edit => "edit",
            Self::Remove => "remove",
        }
    }

    /// The call's `ui_action`, so the server's own log names the button.
    pub fn ui_action(self) -> &'static str {
        match self {
            Self::Load => "annotation_load",
            Self::Add => "annotation_add",
            Self::Edit => "annotation_edit",
            Self::Remove => "annotation_remove",
        }
    }

    fn verb(self) -> &'static str {
        match self {
            Self::Load => "load them",
            Self::Add => "add it",
            Self::Edit => "save the note",
            Self::Remove => "remove it",
        }
    }
}

/// How a call ended, the log line's `outcome=`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    /// The server said no; sending it again would be refused again.
    Refused,
    /// The connection or the server failed.
    Failed,
    /// Not sent: there is no connection.
    Offline,
    /// Not sent: the UI's own check (a note over the cap, nothing selected).
    Invalid,
}

impl Outcome {
    pub const ALL: [Self; 5] = [
        Self::Ok,
        Self::Refused,
        Self::Failed,
        Self::Offline,
        Self::Invalid,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Refused => "refused",
            Self::Failed => "failed",
            Self::Offline => "offline",
            Self::Invalid => "invalid",
        }
    }

    /// A refusal, or a failure worth sending again.
    pub fn of(error: &ClientError) -> Self {
        if super::reader::retryable(error) {
            Self::Failed
        } else {
            Self::Refused
        }
    }
}

/// `pharos: annotation add item=12 kind=bookmark outcome=ok reason=-`. The
/// reason names the value that decided it (the server's own reason carries
/// the size or count it refused).
pub fn log_line(
    action: Action,
    item: ItemRef,
    kind: Option<AnnotationKind>,
    outcome: Outcome,
    reason: &str,
) -> String {
    let reason = reason.trim();
    format!(
        "pharos: annotation {} item={item} kind={} outcome={} reason={}",
        action.label(),
        kind.map_or("-", kind_label),
        outcome.label(),
        if reason.is_empty() { "-" } else { reason }
    )
}

/// The line the reader reads when `action` failed with `error`.
pub fn problem(action: Action, error: &ClientError) -> String {
    match error {
        ClientError::Api {
            kind: "limit",
            reason,
            ..
        } if reason.contains("annotations_per_item") => format!(
            "This holds {MAX_PER_ITEM} bookmarks and notes already, the most it can. Remove one first."
        ),
        ClientError::Api {
            kind: "limit",
            reason,
            ..
        } if reason.contains("note_bytes") => {
            format!("That note is too long: at most {MAX_NOTE_BYTES} bytes ({reason}).")
        }
        e => format!("Couldn't {}: {e}", action.verb()),
    }
}

/// Whether an add may be sent: `Err` carries the line to show beside the
/// disabled button.
pub fn add_gate(online: bool) -> Result<(), &'static str> {
    if online {
        Ok(())
    } else {
        Err(NEEDS_CONNECTION)
    }
}

/// `text` cut to at most `max` bytes, at a character boundary.
pub fn cap_bytes(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.get(..end).unwrap_or_default()
}

/// A selection as the quote to store: runs of whitespace made one space,
/// trimmed, and cut to the server's cap.
pub fn quote_of(selected: &str) -> String {
    let mut out = String::with_capacity(selected.len().min(MAX_QUOTE_BYTES));
    for word in selected.split_whitespace() {
        let more = if out.is_empty() { 0 } else { 1 } + word.len();
        if out.len() + more > MAX_QUOTE_BYTES {
            if out.is_empty() {
                out.push_str(cap_bytes(word, MAX_QUOTE_BYTES));
            }
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// Whether a typed note is over the server's cap; the Save is disabled.
pub fn note_too_long(note: &str) -> bool {
    note.len() > MAX_NOTE_BYTES
}

/// The kind a highlight is stored as: a note when the reader wrote one.
pub fn highlight_kind(note: &str) -> AnnotationKind {
    if note.trim().is_empty() {
        AnnotationKind::Highlight
    } else {
        AnnotationKind::Note
    }
}

/// Where an annotation sits, read from its place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spot {
    /// An EPUB place.
    Text(Locator),
    /// A PDF page.
    Page(PageLocator),
    /// A time in an audiobook track.
    Time(u64),
    /// A place the Kobo app wrote (`kobo:`, V1589): its reader's own, which
    /// this reader cannot follow, so it is listed "from the Kobo" with no
    /// jump.
    Kobo,
    /// A locator this reader does not write (another reader's, or garbled).
    Other,
}

/// What every locator the Kobo app writes starts with (V1589).
pub const KOBO_PREFIX: &str = "kobo:";

pub fn spot(a: &Annotation) -> Spot {
    match &a.place {
        AnnotationPlace::TimeMs(ms) => Spot::Time(*ms),
        AnnotationPlace::Locator(l) if l.starts_with(KOBO_PREFIX) => Spot::Kobo,
        AnnotationPlace::Locator(l) => l
            .parse::<Locator>()
            .map(Spot::Text)
            .or_else(|_| l.parse::<PageLocator>().map(Spot::Page))
            .unwrap_or(Spot::Other),
    }
}

fn rank(a: &Annotation) -> (u8, u64, u64) {
    match spot(a) {
        Spot::Text(l) => (0, u64::from(l.spine), u64::from(l.offset)),
        Spot::Page(p) => (1, u64::from(p.page()), 0),
        Spot::Time(ms) => (2, ms, 0),
        Spot::Kobo => (3, 0, 0),
        Spot::Other => (4, 0, 0),
    }
}

/// Puts `list` in reading order: by place, then the older first.
pub fn sort_reading_order(list: &mut [Annotation]) {
    list.sort_by_key(|a| (rank(a), a.created_at_ms, a.id));
}

/// Puts `a` in `list` in place of the one with its id, or adds it, keeping
/// reading order.
pub fn upsert(list: &mut Vec<Annotation>, a: Annotation) {
    match list.iter_mut().find(|b| b.id == a.id) {
        Some(b) => *b = a,
        None => list.push(a),
    }
    sort_reading_order(list);
}

/// Takes the one with `id` out of `list`; whether there was one.
pub fn remove(list: &mut Vec<Annotation>, id: u64) -> bool {
    let before = list.len();
    list.retain(|a| a.id != id);
    list.len() != before
}

/// "2026-12-21", the day it was made, on the server's clock.
pub fn when_label(ms: i64) -> String {
    crate::views::admin::date_label(ms.div_euclid(1000))
}

/// The device copy of a list, for showing it with no connection.
#[derive(Debug, Serialize, Deserialize)]
struct Cached {
    item: String,
    list: Vec<CachedAnnotation>,
}

#[derive(Debug, Serialize, Deserialize)]
struct CachedAnnotation {
    id: u64,
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    locator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    time_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    end: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    quote: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    note: String,
    created: i64,
    updated: i64,
}

/// `list` (in reading order, at most [`CACHE_CAP`]) as the text kept on the
/// device for `item`.
pub fn cache_text(item: ItemRef, list: &[Annotation]) -> String {
    let cached = Cached {
        item: item.to_string(),
        list: list
            .iter()
            .take(CACHE_CAP)
            .map(|a| {
                let (locator, time_ms) = match &a.place {
                    AnnotationPlace::Locator(l) => (Some(l.clone()), None),
                    AnnotationPlace::TimeMs(ms) => (None, Some(*ms)),
                };
                CachedAnnotation {
                    id: a.id,
                    kind: kind_label(a.kind).to_owned(),
                    locator,
                    time_ms,
                    end: a.end_locator.clone(),
                    quote: a.quote.clone(),
                    note: a.note.clone(),
                    created: a.created_at_ms,
                    updated: a.updated_at_ms,
                }
            })
            .collect(),
    };
    serde_json::to_string(&cached).unwrap_or_default()
}

/// The list kept for `item`, if the text holds one for it. An entry of a
/// kind or place this version does not know is left out.
pub fn from_cache(text: &str, item: ItemRef) -> Option<Vec<Annotation>> {
    let cached: Cached = serde_json::from_str(text).ok()?;
    if cached.item != item.to_string() {
        return None;
    }
    let mut list: Vec<Annotation> = cached
        .list
        .into_iter()
        .take(CACHE_CAP)
        .filter_map(|c| {
            let kind = match c.kind.as_str() {
                "bookmark" => AnnotationKind::Bookmark,
                "highlight" => AnnotationKind::Highlight,
                "note" => AnnotationKind::Note,
                _ => return None,
            };
            let place = match (c.locator, c.time_ms) {
                (Some(l), None) => AnnotationPlace::Locator(l),
                (None, Some(ms)) => AnnotationPlace::TimeMs(ms),
                _ => return None,
            };
            Some(Annotation {
                id: c.id,
                item,
                kind,
                place,
                end_locator: c.end,
                quote: c.quote,
                note: c.note,
                created_at_ms: c.created,
                updated_at_ms: c.updated,
            })
        })
        .collect();
    sort_reading_order(&mut list);
    Some(list)
}

/// Logs one call's end: `info` on success, `warn` on anything else.
pub fn note_log(
    action: Action,
    id: ItemRef,
    kind: Option<AnnotationKind>,
    outcome: Outcome,
    reason: &str,
) {
    let line = log_line(action, id, kind, outcome, reason);
    if outcome == Outcome::Ok {
        platform::info(&line);
    } else {
        platform::warn(&line);
    }
}

/// A user's bookmarks, highlights and notes on one item (a book, or an
/// audiobook's track), and the calls that change them. Every field is a
/// signal (or plain data), so it is `Copy`.
#[derive(Clone, Copy)]
pub struct Notes {
    /// The call's `ui_route`, and the device copy's key.
    route: &'static str,
    key: &'static str,
    /// The app's offline library: set while the server cannot be reached.
    device: Signal<Option<Rc<OfflineLibrary>>>,
    /// The platform's own word that it is offline (a browser's `onLine`).
    offline_now: fn() -> bool,
    pub id: ItemRef,
    api: Signal<Option<NativeApi>>,
    pub list: Signal<Vec<Annotation>>,
    /// The list is the device's copy: the server could not be asked.
    pub stale: Signal<bool>,
    /// The last call's failure, shown as an alert.
    pub problem: Signal<Option<String>>,
    pub busy: Signal<bool>,
    loaded: Signal<bool>,
}

impl Notes {
    /// Notes on `id`, with the device copy kept under `key` shown first.
    /// Call inside a hook: it makes signals.
    pub(super) fn new(
        id: ItemRef,
        ctx: &Ctx,
        route: &'static str,
        key: &'static str,
        offline_now: fn() -> bool,
    ) -> Self {
        let api = ctx.api;
        let cached = platform::stored_theme(key)
            .ok()
            .flatten()
            .and_then(|text| from_cache(&text, id));
        let stale = cached.is_some();
        Self {
            route,
            key,
            device: ctx.offline,
            offline_now,
            id,
            api,
            list: Signal::new(cached.unwrap_or_default()),
            stale: Signal::new(stale),
            problem: Signal::new(None),
            busy: Signal::new(false),
            loaded: Signal::new(false),
        }
    }

    /// Whether adding, editing and removing can be sent now. Subscribes.
    pub fn online(&self) -> bool {
        self.api.read().is_some() && self.device.read().is_none() && !(self.offline_now)()
    }

    fn api(&self) -> Option<NativeApi> {
        if self.device.peek().is_some() || (self.offline_now)() {
            return None;
        }
        self.api.peek().clone()
    }

    /// Keeps `list` as the shown and the device's copy.
    fn set(mut self, list: Vec<Annotation>) {
        if let Err(e) = platform::store_theme(self.key, &cache_text(self.id, &list)) {
            platform::warn(&format!(
                "pharos: annotation cache write failed item={} error={e}",
                self.id
            ));
        }
        self.list.set(list);
    }

    fn fail(mut self, action: Action, kind: Option<AnnotationKind>, e: &ClientError) {
        note_log(action, self.id, kind, Outcome::of(e), &e.to_string());
        self.problem.set(Some(problem(action, e)));
    }

    /// Asks the server for the list, once the connection is up.
    pub fn load(mut self) {
        if *self.loaded.peek() {
            return;
        }
        let Some(api) = self.api() else {
            note_log(
                Action::Load,
                self.id,
                None,
                Outcome::Offline,
                "no connection; showing the device copy",
            );
            return;
        };
        self.loaded.set(true);
        spawn(async move {
            let ui = call(self.route, Action::Load.ui_action());
            match api.annotations(&ui, self.id).await {
                Ok(mut list) => {
                    sort_reading_order(&mut list);
                    note_log(
                        Action::Load,
                        self.id,
                        None,
                        Outcome::Ok,
                        &format!("held={}", list.len()),
                    );
                    self.stale.set(false);
                    self.problem.set(None);
                    self.set(list);
                }
                Err(e) => {
                    self.loaded.set(false);
                    self.stale.set(true);
                    self.fail(Action::Load, None, &e);
                }
            }
        });
    }

    /// Adds `new`; `done` runs once it is stored.
    pub fn add(mut self, new: NewAnnotation, done: impl FnOnce() + 'static) {
        let kind = Some(new.kind);
        let Some(api) = self.api() else {
            note_log(
                Action::Add,
                self.id,
                kind,
                Outcome::Offline,
                "no connection",
            );
            self.problem.set(Some(NEEDS_CONNECTION.to_owned()));
            return;
        };
        self.busy.set(true);
        spawn(async move {
            let ui = call(self.route, Action::Add.ui_action());
            let answer = api.add_annotation(&ui, self.id, &new).await;
            self.busy.set(false);
            match answer {
                Ok(stored) => {
                    note_log(
                        Action::Add,
                        self.id,
                        kind,
                        Outcome::Ok,
                        &format!(
                            "id={} quote_bytes={} note_bytes={}",
                            stored.id,
                            new.quote.len(),
                            new.note.len()
                        ),
                    );
                    self.problem.set(None);
                    let mut list = self.list.peek().clone();
                    upsert(&mut list, stored);
                    self.set(list);
                    done();
                }
                Err(e) => self.fail(Action::Add, kind, &e),
            }
        });
    }

    pub fn edit(mut self, annotation: u64, note: String, done: impl FnOnce() + 'static) {
        let kind = self
            .list
            .peek()
            .iter()
            .find(|a| a.id == annotation)
            .map(|a| a.kind);
        let Some(api) = self.api() else {
            note_log(
                Action::Edit,
                self.id,
                kind,
                Outcome::Offline,
                "no connection",
            );
            self.problem
                .set(Some("Saving a note needs the connection.".to_owned()));
            return;
        };
        self.busy.set(true);
        spawn(async move {
            let ui = call(self.route, Action::Edit.ui_action());
            let answer = api.edit_annotation(&ui, annotation, &note).await;
            self.busy.set(false);
            match answer {
                Ok(stored) => {
                    note_log(
                        Action::Edit,
                        self.id,
                        kind,
                        Outcome::Ok,
                        &format!("id={annotation} note_bytes={}", note.len()),
                    );
                    self.problem.set(None);
                    let mut list = self.list.peek().clone();
                    upsert(&mut list, stored);
                    self.set(list);
                    done();
                }
                Err(e) => self.fail(Action::Edit, kind, &e),
            }
        });
    }

    pub fn remove(mut self, annotation: u64) {
        let kind = self
            .list
            .peek()
            .iter()
            .find(|a| a.id == annotation)
            .map(|a| a.kind);
        let Some(api) = self.api() else {
            note_log(
                Action::Remove,
                self.id,
                kind,
                Outcome::Offline,
                "no connection",
            );
            self.problem
                .set(Some("Removing needs the connection.".to_owned()));
            return;
        };
        self.busy.set(true);
        spawn(async move {
            let ui = call(self.route, Action::Remove.ui_action());
            let answer = api.remove_annotation(&ui, annotation).await;
            self.busy.set(false);
            match answer {
                Ok(()) => {
                    note_log(
                        Action::Remove,
                        self.id,
                        kind,
                        Outcome::Ok,
                        &format!("id={annotation}"),
                    );
                    self.problem.set(None);
                    let mut list = self.list.peek().clone();
                    remove(&mut list, annotation);
                    self.set(list);
                }
                Err(e) => self.fail(Action::Remove, kind, &e),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use std::collections::HashSet;

    fn at(id: u64, locator: &str, created: i64) -> Annotation {
        Annotation {
            id,
            item: ItemRef::Real(7),
            kind: AnnotationKind::Bookmark,
            place: AnnotationPlace::Locator(locator.into()),
            end_locator: String::new(),
            quote: String::new(),
            note: String::new(),
            created_at_ms: created,
            updated_at_ms: created,
        }
    }

    fn timed(id: u64, ms: u64) -> Annotation {
        Annotation {
            place: AnnotationPlace::TimeMs(ms),
            ..at(id, "", 0)
        }
    }

    #[test]
    fn reading_order_is_by_place_not_by_when_made() {
        let mut list = vec![
            at(1, "epub1:3:10", 100),
            at(2, "epub1:1:900", 200),
            at(3, "epub1:3:2", 300),
            at(4, "garbled", 50),
            at(5, "epub1:3:10", 50),
        ];
        sort_reading_order(&mut list);
        let ids: Vec<u64> = list.iter().map(|a| a.id).collect();
        // Same place: the older first; an unknown locator last.
        assert_eq!(ids, [2, 3, 5, 1, 4]);
    }

    #[test]
    fn pages_and_times_sort_numerically() {
        let mut pages = vec![
            at(1, "pdf1:10", 0),
            at(2, "pdf1:9", 0),
            at(3, "pdf1:100", 0),
        ];
        sort_reading_order(&mut pages);
        assert_eq!(pages.iter().map(|a| a.id).collect::<Vec<_>>(), [2, 1, 3]);
        let mut times = vec![timed(1, 61_000), timed(2, 5_000), timed(3, 3_600_000)];
        sort_reading_order(&mut times);
        assert_eq!(times.iter().map(|a| a.id).collect::<Vec<_>>(), [2, 1, 3]);
    }

    #[test]
    fn upsert_replaces_by_id_and_keeps_order() {
        let mut list = vec![at(1, "epub1:0:5", 0), at(2, "epub1:0:9", 0)];
        upsert(&mut list, at(3, "epub1:0:1", 0));
        assert_eq!(list.iter().map(|a| a.id).collect::<Vec<_>>(), [3, 1, 2]);
        let mut edited = at(1, "epub1:0:5", 0);
        edited.note = "Synthetic note".into();
        upsert(&mut list, edited);
        assert_eq!(list.len(), 3);
        assert_eq!(list[1].note, "Synthetic note");
        assert!(remove(&mut list, 3));
        assert!(!remove(&mut list, 3));
        assert_eq!(list.len(), 2);
    }

    #[test]
    fn labels_are_stable_and_distinct() {
        let actions: HashSet<_> = Action::ALL.iter().map(|a| a.label()).collect();
        assert_eq!(actions.len(), Action::ALL.len());
        let outcomes: HashSet<_> = Outcome::ALL.iter().map(|o| o.label()).collect();
        assert_eq!(outcomes.len(), Outcome::ALL.len());
        assert_eq!(kind_label(AnnotationKind::Bookmark), "bookmark");
        assert_eq!(kind_label(AnnotationKind::Highlight), "highlight");
        assert_eq!(kind_label(AnnotationKind::Note), "note");
        assert_eq!(Action::Add.ui_action(), "annotation_add");
    }

    #[test]
    fn the_log_line_names_action_item_kind_outcome_and_reason() {
        let line = log_line(
            Action::Add,
            ItemRef::Real(12),
            Some(AnnotationKind::Bookmark),
            Outcome::Ok,
            "",
        );
        assert_eq!(
            line,
            "pharos: annotation add item=12 kind=bookmark outcome=ok reason=-"
        );
        let refused = ClientError::Api {
            kind: "limit",
            reason: "quote_bytes is 2000, at most 1024".into(),
            trace_id: String::new(),
        };
        let line = log_line(
            Action::Add,
            ItemRef::Real(12),
            Some(AnnotationKind::Highlight),
            Outcome::of(&refused),
            &refused.to_string(),
        );
        assert!(
            line.contains("outcome=failed"),
            "limit is retryable: {line}"
        );
        assert!(line.ends_with("reason=limit: quote_bytes is 2000, at most 1024"));
        let invalid = ClientError::Api {
            kind: "invalid",
            reason: "x".into(),
            trace_id: String::new(),
        };
        assert_eq!(Outcome::of(&invalid), Outcome::Refused);
        assert!(log_line(
            Action::Load,
            ItemRef::Real(1),
            None,
            Outcome::Offline,
            "offline"
        )
        .contains("kind=- outcome=offline reason=offline"));
    }

    #[test]
    fn problems_name_the_limit_that_was_hit() {
        let full = ClientError::Api {
            kind: "limit",
            reason: "annotations_per_item is 2000, at most 2000".into(),
            trace_id: String::new(),
        };
        assert!(problem(Action::Add, &full).contains("2000"));
        let other = ClientError::Api {
            kind: "notFound",
            reason: "annotation 9".into(),
            trace_id: String::new(),
        };
        assert_eq!(
            problem(Action::Remove, &other),
            "Couldn't remove it: notFound: annotation 9"
        );
    }

    #[test]
    fn adding_is_gated_on_the_connection() {
        assert_eq!(add_gate(true), Ok(()));
        assert_eq!(add_gate(false), Err(NEEDS_CONNECTION));
    }

    #[test]
    fn quotes_are_tidied_and_capped_at_a_character_boundary() {
        assert_eq!(quote_of("  a\n\n b\tc  "), "a b c");
        let long = "é".repeat(MAX_QUOTE_BYTES);
        let q = quote_of(&long);
        assert!(q.len() <= MAX_QUOTE_BYTES);
        assert_eq!(q.chars().count(), MAX_QUOTE_BYTES / 2);
        let words = "word ".repeat(400);
        let q = quote_of(&words);
        assert!(q.len() <= MAX_QUOTE_BYTES && q.ends_with("word"));
        assert_eq!(cap_bytes("aé", 2), "a");
        assert!(!note_too_long(&"n".repeat(MAX_NOTE_BYTES)));
        assert!(note_too_long(&"n".repeat(MAX_NOTE_BYTES + 1)));
    }

    #[test]
    fn a_note_makes_a_highlight_a_note() {
        assert_eq!(highlight_kind("  "), AnnotationKind::Highlight);
        assert_eq!(highlight_kind("Synthetic thought"), AnnotationKind::Note);
    }

    #[test]
    fn spots_tell_the_formats_apart() {
        assert!(matches!(spot(&at(1, "epub1:2:3", 0)), Spot::Text(_)));
        assert!(matches!(spot(&at(1, "pdf1:4", 0)), Spot::Page(p) if p.page() == 4));
        assert_eq!(spot(&timed(1, 9)), Spot::Time(9));
        assert_eq!(spot(&at(1, "kobo:b:1", 0)), Spot::Kobo);
        assert_eq!(spot(&at(1, "kobo:r:3.0", 0)), Spot::Kobo);
        assert_eq!(spot(&at(1, "elsewhere:1", 0)), Spot::Other);
    }

    #[test]
    fn the_device_copy_round_trips_for_its_item_only_and_is_capped() {
        let mut a = at(1, "epub1:0:4", 10);
        a.kind = AnnotationKind::Note;
        a.end_locator = "epub1:0:9".into();
        a.quote = "Synthetic quote".into();
        a.note = "Synthetic note".into();
        let list = vec![a, timed(2, 500)];
        let text = cache_text(ItemRef::Real(7), &list);
        assert_eq!(from_cache(&text, ItemRef::Real(7)).unwrap(), list);
        assert_eq!(from_cache(&text, ItemRef::Real(8)), None);
        assert_eq!(from_cache("not json", ItemRef::Real(7)), None);
        let many: Vec<_> = (0..CACHE_CAP as u64 + 50)
            .map(|i| at(i, &format!("epub1:0:{i}"), 0))
            .collect();
        let back = from_cache(&cache_text(ItemRef::Real(7), &many), ItemRef::Real(7)).unwrap();
        assert_eq!(back.len(), CACHE_CAP);
    }

    #[test]
    fn when_is_the_day() {
        assert_eq!(when_label(0), "1970-01-01");
        assert_eq!(when_label(86_400_000 + 5), "1970-01-02");
    }
}
