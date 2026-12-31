//! Bookmarks, highlights and notes kept with the account (spec 051 FR-905,
//! FR-504 on the Kobo; V1589).
//!
//! The reader (`kobo-read`) keeps a book's marks in its `Memory`: bookmarks
//! and paragraph highlights at a block, and range annotations with an
//! optional note. Pharos keeps a user's annotations per item, served to this
//! app over `/Users/{userId}/Items/{itemId}/Annotations`. A sync compares the
//! two and a small per-book record of what was on both sides after the last
//! one, so a mark missing from one side is told apart: in the record, it was
//! deleted there and goes from the other side too; not in it, it is new and
//! is copied across.
//!
//! # Locators
//!
//! The reader's places are its own (a block index, and a byte offset in the
//! block's text), which the web reader cannot follow, and the web reader's
//! are not this reader's. So every mark this app sends carries a locator
//! starting [`PREFIX`]: `kobo:b:<block>` for a bookmark, `kobo:p:<block>` for
//! a paragraph highlight (as its start and end), and
//! `kobo:r:<block>.<offset>` for each end of a range, which goes up as a
//! highlight with its note. The web reader lists those as "from the Kobo"
//! without a jump. Annotations whose locator is not one of these (the web
//! reader's own) are left alone here: never pulled, never deleted, only
//! counted (`foreign`).
//!
//! Nothing here touches the runtime, so all of it is tested on the host.

use crate::api::query_escape;
use kobo_json::{ObjectBuilder, Value};
use kobo_read::{Annotation, Memory, TextPosition, TextRange};
use std::collections::BTreeMap;

/// What every locator this app writes starts with.
pub const PREFIX: &str = "kobo:";
/// The most annotations pharos keeps for one user on one item.
pub const SERVER_CAP: usize = 2000;
/// The most marks this app keeps in step for one book: the server's cap.
pub const MAX_MARKS: usize = SERVER_CAP;
/// The most bytes of a note sent; pharos refuses more, as `kobo-read` does.
pub const MAX_NOTE_BYTES: usize = 4096;
/// What a book's sync record is kept under in the app store, ahead of the
/// book's id.
pub const RECORD_PREFIX: &str = "ann-";
/// The most annotations asked for at once. A list is read a page at a time
/// so no answer passes the runtime's fetch cap: an annotation is at most
/// 1 KiB of locator each end, a 1 KiB quote and a 4 KiB note, about 43 KiB
/// escaped at worst, so a page stays near 2 MiB.
pub const PAGE: usize = 50;
/// The most pages read for one book: the server's cap, and one more for an
/// answer that ends on a page boundary.
pub const MAX_PAGES: usize = SERVER_CAP / PAGE + 1;
const _: () = assert!(PAGE * MAX_PAGES > SERVER_CAP);

/// One mark, as both sides can name it.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Mark {
    Bookmark(u32),
    /// A whole paragraph highlighted (`kobo-read`'s paragraph set).
    Paragraph(u32),
    /// A range of text, with its note (empty for none).
    Range {
        start: (u32, u32),
        end: (u32, u32),
        note: String,
    },
}

impl Mark {
    /// What makes two marks the same one, whatever their note.
    #[must_use]
    pub fn key(&self) -> String {
        match self {
            Self::Bookmark(block) => format!("b:{block}"),
            Self::Paragraph(block) => format!("p:{block}"),
            Self::Range { start, end, .. } => {
                format!("r:{}.{}-{}.{}", start.0, start.1, end.0, end.1)
            }
        }
    }

    /// A range that selects nothing (start at or past its end). `kobo-read`
    /// drops one when it reads a memory back, so it is never taken here.
    #[must_use]
    pub fn is_empty_range(&self) -> bool {
        matches!(self, Self::Range { start, end, .. } if start >= end)
    }

    #[must_use]
    pub fn note(&self) -> &str {
        match self {
            Self::Range { note, .. } => note,
            Self::Bookmark(_) | Self::Paragraph(_) => "",
        }
    }

    /// The body that adds this mark on pharos.
    #[must_use]
    pub fn add_body(&self) -> String {
        let (kind, start, end) = match self {
            Self::Bookmark(block) => ("Bookmark", format!("{PREFIX}b:{block}"), String::new()),
            Self::Paragraph(block) => (
                "Highlight",
                format!("{PREFIX}p:{block}"),
                format!("{PREFIX}p:{block}"),
            ),
            Self::Range { start, end, .. } => (
                "Highlight",
                format!("{PREFIX}r:{}.{}", start.0, start.1),
                format!("{PREFIX}r:{}.{}", end.0, end.1),
            ),
        };
        let mut body = ObjectBuilder::new()
            .set("Kind", kind)
            .set("Locator", start.as_str());
        if !end.is_empty() {
            body = body.set("EndLocator", end.as_str());
        }
        if !self.note().is_empty() {
            body = body.set("Note", self.note());
        }
        body.build().to_json()
    }

    /// The mark pharos's `kind`, `locator`, `end` and `note` name, when they
    /// are one this app wrote; `None` for the web reader's own.
    #[must_use]
    pub fn from_server(kind: &str, locator: &str, end: &str, note: &str) -> Option<Self> {
        let place = locator.strip_prefix(PREFIX)?;
        let block = |text: &str| text.parse::<u32>().ok();
        let point = |text: &str| {
            let (block, offset) = text.split_once('.')?;
            Some((block.parse().ok()?, offset.parse().ok()?))
        };
        match (kind, place.split_once(':')?) {
            ("Bookmark", ("b", at)) => Some(Self::Bookmark(block(at)?)),
            ("Highlight", ("p", at)) => Some(Self::Paragraph(block(at)?)),
            ("Highlight" | "Note", ("r", at)) => {
                let end = point(end.strip_prefix(PREFIX)?.strip_prefix("r:")?)?;
                let start = point(at)?;
                (start <= end).then(|| Self::Range {
                    start,
                    end,
                    note: note.to_owned(),
                })
            }
            _ => None,
        }
    }
}

/// The marks a book's memory holds, at most [`MAX_MARKS`].
#[must_use]
pub fn device_marks(memory: &Memory) -> Vec<Mark> {
    memory
        .bookmarks
        .iter()
        .map(|block| Mark::Bookmark(*block))
        .chain(
            memory
                .highlights
                .iter()
                .map(|block| Mark::Paragraph(*block)),
        )
        .chain(memory.annotations.values().map(|annotation| Mark::Range {
            start: (annotation.range.start.block, annotation.range.start.offset),
            end: (annotation.range.end.block, annotation.range.end.offset),
            note: annotation.note.clone().unwrap_or_default(),
        }))
        .take(MAX_MARKS)
        .collect()
}

/// A mark pharos holds, by its id there.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Held {
    /// The first copy, the one kept in step.
    pub id: u64,
    pub mark: Mark,
    /// Later copies of the same mark (two readers pushing at once), deleted
    /// with it, and edited with it.
    pub copies: Vec<u64>,
    /// The copies whose note is not the first's (one edited elsewhere, or an
    /// edit that reached only some). The owner may have written that note on
    /// purpose, so it is rewritten only by a note changed on this reader
    /// since the last sync, or when it still owes one
    /// ([`Record::pending`]).
    pub stale: Vec<u64>,
    /// The fingerprint of the note each id holds, first copy included, so
    /// a retry can tell whether a copy still holds what it held when it
    /// missed a note.
    pub prints: BTreeMap<u64, u32>,
}

impl Held {
    /// Every id pharos holds this mark under.
    pub fn ids(&self) -> impl Iterator<Item = u64> + '_ {
        std::iter::once(self.id).chain(self.copies.iter().copied())
    }
}

/// What pharos listed: the marks this app wrote, and how many it holds in
/// all (the web reader's included).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Listed {
    pub held: Vec<Held>,
    pub total: usize,
}

impl Listed {
    /// The annotations pharos holds that are not this app's: every id
    /// listed, less each id of this app's marks, copies included.
    #[must_use]
    pub fn foreign(&self) -> usize {
        let mine: usize = self.held.iter().map(|held| 1 + held.copies.len()).sum();
        self.total.saturating_sub(mine)
    }
}

impl Listed {
    /// The list `entries` make: each annotation by id, with the mark it is
    /// when this app wrote it. An id listed twice (a page boundary moved) is
    /// counted once.
    #[must_use]
    pub fn from_entries(entries: &[(u64, Option<Mark>)]) -> Self {
        let mut seen = std::collections::BTreeSet::new();
        let mut held: Vec<Held> = Vec::new();
        for (id, mark) in entries {
            if !seen.insert(*id) {
                continue;
            }
            let Some(mark) = mark else {
                continue;
            };
            match held.iter_mut().find(|h| h.mark.key() == mark.key()) {
                Some(first) => {
                    first.copies.push(*id);
                    first.prints.insert(*id, fingerprint(mark.note()));
                    if first.mark.note() != mark.note() {
                        first.stale.push(*id);
                    }
                }
                None => held.push(Held {
                    id: *id,
                    mark: mark.clone(),
                    copies: Vec::new(),
                    stale: Vec::new(),
                    prints: BTreeMap::from([(*id, fingerprint(mark.note()))]),
                }),
            }
        }
        Self {
            held,
            total: seen.len(),
        }
    }
}

/// One page of pharos's list: each annotation by id, with the mark it is
/// when this app wrote it, how many the whole list holds, and the list's
/// revision.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Page {
    pub entries: Vec<(u64, Option<Mark>)>,
    pub total: usize,
    /// Pharos's `Revision`: the same on every page while the list is
    /// unchanged, different after any add, edit or delete. A page that
    /// differs from the first in it was read from another list. `None`
    /// from a server that sends none.
    pub revision: Option<String>,
    /// Each annotation's `UpdatedAtMs`, by id, where pharos sent one: a note
    /// written to it names this time, so it lands only while nothing else
    /// changed the annotation since this list (V1589).
    pub stamps: BTreeMap<u64, i64>,
}

/// Reads one page of pharos's list. `None` when it is not one. A server
/// that sends no `TotalRecordCount` sent the whole list.
#[must_use]
pub fn parse_page(bytes: &[u8]) -> Option<Page> {
    let reply = kobo_json::parse(std::str::from_utf8(bytes).ok()?).ok()?;
    let items = reply.get("Items").and_then(Value::as_array)?;
    let text = |item: &Value, key: &str| {
        item.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let mut entries = Vec::new();
    let mut stamps = BTreeMap::new();
    for item in items {
        let Some(id) = item
            .get("Id")
            .and_then(Value::as_i64)
            .and_then(|id| u64::try_from(id).ok())
        else {
            continue;
        };
        let mark = Mark::from_server(
            &text(item, "Kind"),
            &text(item, "Locator"),
            &text(item, "EndLocator"),
            &text(item, "Note"),
        );
        if let Some(stamp) = item.get("UpdatedAtMs").and_then(Value::as_i64) {
            stamps.insert(id, stamp);
        }
        entries.push((id, mark));
    }
    let total = reply
        .get("TotalRecordCount")
        .and_then(Value::as_i64)
        .and_then(|total| usize::try_from(total).ok())
        .unwrap_or(entries.len());
    let revision = reply
        .get("Revision")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some(Page {
        entries,
        total,
        revision,
        stamps,
    })
}

/// Reads a whole list in one answer. `None` when it is not one.
#[cfg(test)]
#[must_use]
pub fn parse_list(bytes: &[u8]) -> Option<Listed> {
    parse_page(bytes).map(|page| Listed::from_entries(&page.entries))
}

/// A short fingerprint of a note (FNV-1a), so the record stays small and
/// still says which side changed a note since the last sync.
#[must_use]
pub fn fingerprint(note: &str) -> u32 {
    note.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    })
}

/// What was on both sides after the last sync of one book, for one account:
/// each mark's key and its note's fingerprint, and the copies a note sent
/// from here has not reached.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Record {
    pub user: String,
    pub keys: BTreeMap<String, u32>,
    /// By mark key, the pharos ids that still owe the mark's note (another
    /// copy took it and they did not), each with the fingerprint of the
    /// note it held then. Each is sent this reader's note until it takes
    /// it, pharos no longer lists it, or it holds another note than that
    /// one: an edit made there since, which a retry must not overwrite.
    pub pending: BTreeMap<String, BTreeMap<u64, u32>>,
}

impl Record {
    #[must_use]
    pub fn new(user: &str) -> Self {
        Self {
            user: user.to_owned(),
            keys: BTreeMap::new(),
            pending: BTreeMap::new(),
        }
    }

    /// `v1 <user>`, a line `<key> <fingerprint>` per mark, then a line
    /// `owes/<key>/<id> <fingerprint>` per copy still owing a note, with the
    /// note it held then. An owed line has the shape of a mark's line, under
    /// a key no mark has, so an older app (rolled back to) still reads the
    /// record, keeps its baseline, and passes the line by.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut text = format!("v1 {}\n", self.user);
        for (key, print) in &self.keys {
            text.push_str(&format!("{key} {print:08x}\n"));
        }
        for (key, ids) in &self.pending {
            for (id, print) in ids {
                text.push_str(&format!("{OWES}{key}/{id} {print:08x}\n"));
            }
        }
        text.into_bytes()
    }

    /// Reads one back, for `user`: a record written for another account, or
    /// one that cannot be read, is none, so nothing is taken as deleted.
    #[must_use]
    pub fn decode(bytes: &[u8], user: &str) -> Option<Self> {
        let text = std::str::from_utf8(bytes).ok()?;
        let mut lines = text.lines();
        if lines.next()? != format!("v1 {user}") {
            return None;
        }
        let mut record = Self::new(user);
        for line in lines.take(MAX_MARKS + SERVER_CAP) {
            let (key, print) = line.split_once(' ')?;
            if let Some(owes) = key.strip_prefix(OWES) {
                let (key, id) = owes.rsplit_once('/')?;
                record
                    .pending
                    .entry(key.to_owned())
                    .or_default()
                    .insert(id.parse().ok()?, u32::from_str_radix(print, 16).ok()?);
                continue;
            }
            record
                .keys
                .insert(key.to_owned(), u32::from_str_radix(print, 16).ok()?);
        }
        Some(record)
    }
}

/// The prefix of a record line naming a copy that owes a note. No mark's
/// key starts with it.
const OWES: &str = "owes/";

/// The store key of `book`'s record, when its id makes one.
#[must_use]
pub fn record_key(book: &str) -> Option<String> {
    let key = format!("{RECORD_PREFIX}{}", book.to_ascii_lowercase());
    kobo_sdk::is_valid_key(&key).then_some(key)
}

/// What one sync does.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Plan {
    /// Marks to add on pharos.
    pub push: Vec<Mark>,
    /// Notes changed here, to send to the annotation with this id.
    pub push_notes: Vec<(u64, Mark)>,
    /// Annotations deleted here since the last sync, by id on pharos.
    pub remove_there: Vec<u64>,
    /// Marks to add here.
    pub pull: Vec<Mark>,
    /// Notes changed on pharos, to take here.
    pub pull_notes: Vec<Mark>,
    /// Marks deleted on pharos since the last sync, to take away here.
    pub remove_here: Vec<Mark>,
    /// Marks to push that pharos has no room for (its cap is per item).
    pub refused: usize,
    /// Marks the same on both sides already.
    pub agreed: Vec<Mark>,
    /// Notes changed on both sides: this reader's note wins.
    pub conflicts: usize,
    /// Copies with a note other than the first's that this sync leaves as
    /// they are, since no edit made here says to rewrite them.
    pub kept_apart: usize,
    /// The record's pending copies that pharos still lists without this
    /// reader's note: still owed until a send of it lands.
    pub owed: BTreeMap<String, BTreeMap<u64, u32>>,
}

/// Compares `device` and `listed` against `record` (`None` when this book was
/// never synced for this account).
#[must_use]
pub fn plan(device: &[Mark], listed: &Listed, record: Option<&Record>) -> Plan {
    let mut plan = Plan::default();
    let was = |key: &str| record.and_then(|record| record.keys.get(key)).copied();
    let there: BTreeMap<String, &Held> = listed.held.iter().map(|h| (h.mark.key(), h)).collect();
    let here: BTreeMap<String, &Mark> = device.iter().map(|mark| (mark.key(), mark)).collect();
    for (key, mark) in &here {
        match (there.get(key), was(key)) {
            (Some(held), last) => {
                let (mine, theirs) = (mark.note(), held.mark.note());
                // Whether the record shows the note was changed here: only
                // then may a copy with its own note be rewritten.
                let edited = last.is_some_and(|last| last != fingerprint(mine));
                // Owed while listed with the note it held when it missed
                // ours: one holding another has been edited there since,
                // and is no longer owed (V1589).
                let mut owed: BTreeMap<u64, u32> = record
                    .and_then(|record| record.pending.get(key))
                    .map(|ids| {
                        ids.iter()
                            .filter(|(id, print)| held.prints.get(id) == Some(print))
                            .map(|(id, print)| (*id, *print))
                            .collect()
                    })
                    .unwrap_or_default();
                let send = |id: u64| (id, (*mark).clone());
                if mine == theirs {
                    plan.agreed.push((*mark).clone());
                    // A copy that agrees with the first has the note.
                    owed.retain(|id, _| held.stale.contains(id));
                    // Edited here, and the first copy has it already, or
                    // owed: an edit that has not yet reached the others.
                    for id in &held.stale {
                        if edited || owed.contains_key(id) {
                            plan.push_notes.push(send(*id));
                        } else {
                            plan.kept_apart += 1;
                        }
                    }
                } else if !edited && owed.contains_key(&held.id) {
                    // The first copy never took the note sent: what it
                    // holds is the old one, not a change to pull.
                    plan.push_notes.extend(owed.keys().copied().map(send));
                    // A copy with its own note that owes nothing is left
                    // as it is, and counted so.
                    plan.kept_apart += held
                        .stale
                        .iter()
                        .filter(|id| !owed.contains_key(id))
                        .count();
                } else if last == Some(fingerprint(mine)) {
                    plan.pull_notes.push(held.mark.clone());
                    plan.kept_apart += held
                        .stale
                        .iter()
                        .filter(|id| !owed.contains_key(id))
                        .count();
                } else {
                    if last != Some(fingerprint(theirs)) {
                        plan.conflicts += 1;
                    }
                    // Every copy, so none keeps the old note; with no record
                    // to show an edit, not the ones with their own.
                    let apart = |id: &u64| !edited && held.stale.contains(id);
                    plan.kept_apart += held.ids().filter(apart).count();
                    plan.push_notes
                        .extend(held.ids().filter(|id| !apart(id)).map(send));
                }
                if !owed.is_empty() {
                    plan.owed.insert(key.clone(), owed);
                }
            }
            (None, Some(_)) => plan.remove_here.push((*mark).clone()),
            (None, None) => plan.push.push((*mark).clone()),
        }
    }
    for (key, held) in &there {
        if here.contains_key(key) {
            continue;
        }
        // An empty range is never here (`kobo-read` drops it), so its
        // absence is no deletion, whatever a record says: it is offered to
        // the pull, which refuses it.
        if was(key).is_some() && !held.mark.is_empty_range() {
            plan.remove_there.extend(held.ids());
        } else {
            plan.pull.push(held.mark.clone());
        }
    }
    let room = SERVER_CAP.saturating_sub(listed.total.saturating_sub(plan.remove_there.len()));
    if plan.push.len() > room {
        plan.refused = plan.push.len() - room;
        plan.push.truncate(room);
    }
    let held_here = here.len() - plan.remove_here.len();
    plan.pull.truncate(MAX_MARKS.saturating_sub(held_here));
    plan
}

/// What [`apply`] did to a reader's memory.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Applied {
    /// How many marks changed.
    pub changed: usize,
    /// The keys of marks pulled, or notes taken, that the memory could not
    /// hold as pharos has them: no room for another range, or a note longer
    /// than the reader keeps. The record must not say they are here.
    pub refused: Vec<String>,
}

/// Puts `plan`'s changes for this reader into `memory`: marks pulled, notes
/// taken, marks deleted on pharos taken away.
pub fn apply(memory: &mut Memory, plan: &Plan) -> Applied {
    let mut applied = Applied::default();
    let find = |memory: &Memory, start: (u32, u32), end: (u32, u32)| {
        memory
            .annotations
            .iter()
            .find(|(_, a)| {
                (a.range.start.block, a.range.start.offset) == start
                    && (a.range.end.block, a.range.end.offset) == end
            })
            .map(|(id, _)| *id)
    };
    for mark in &plan.remove_here {
        let gone = match mark {
            Mark::Bookmark(block) => memory.bookmarks.remove(block),
            Mark::Paragraph(block) => memory.highlights.remove(block),
            Mark::Range { start, end, .. } => find(memory, *start, *end)
                .and_then(|id| memory.annotations.remove(&id))
                .is_some(),
        };
        applied.changed += usize::from(gone);
    }
    for mark in plan.pull.iter().chain(&plan.pull_notes) {
        if mark.note().len() > MAX_NOTE_BYTES || mark.is_empty_range() {
            applied.refused.push(mark.key());
            continue;
        }
        let note = (!mark.note().is_empty()).then(|| mark.note().to_owned());
        let took = match mark {
            Mark::Bookmark(block) => memory.bookmarks.insert(*block),
            Mark::Paragraph(block) => memory.highlights.insert(*block),
            Mark::Range { start, end, .. } => {
                if let Some(id) = find(memory, *start, *end) {
                    match memory.annotations.get_mut(&id) {
                        Some(held) if held.note != note => {
                            held.note = note;
                            true
                        }
                        _ => false,
                    }
                } else if memory.annotations.len() < kobo_read::MAX_ANNOTATIONS {
                    let id = memory.next_annotation_id.max(1);
                    memory.next_annotation_id = id.saturating_add(1);
                    memory.annotations.insert(
                        id,
                        Annotation {
                            id,
                            range: TextRange {
                                start: TextPosition {
                                    block: start.0,
                                    offset: start.1,
                                },
                                end: TextPosition {
                                    block: end.0,
                                    offset: end.1,
                                },
                            },
                            note,
                        },
                    );
                    true
                } else {
                    applied.refused.push(mark.key());
                    false
                }
            }
        };
        applied.changed += usize::from(took);
    }
    applied
}

/// `memory` with no marks in it: where the reader was, its type size and
/// light, kept; its bookmarks, highlights and notes, which belong to the
/// account that made them (V1589), gone.
#[must_use]
pub fn without_marks(mut memory: Memory) -> Memory {
    memory.bookmarks.clear();
    memory.highlights.clear();
    memory.annotations.clear();
    memory
}

/// The list of `book`'s annotations on pharos.
#[must_use]
pub fn list_url(server: &str, user: &str, book: &str) -> String {
    format!(
        "{server}/Users/{}/Items/{}/Annotations",
        query_escape(user),
        query_escape(book)
    )
}

/// One page of `book`'s annotations on pharos, from the `start`th.
#[must_use]
pub fn page_url(server: &str, user: &str, book: &str, start: usize) -> String {
    format!(
        "{}?StartIndex={start}&Limit={PAGE}",
        list_url(server, user, book)
    )
}

/// Where a note edit of annotation `id` goes.
#[must_use]
pub fn edit_url(server: &str, user: &str, book: &str, id: u64) -> String {
    format!("{}/{id}", list_url(server, user, book))
}

/// Where a delete of annotation `id` goes: a POST, as the runtime sends no
/// DELETE.
#[must_use]
pub fn delete_url(server: &str, user: &str, book: &str, id: u64) -> String {
    format!("{}/{id}/Delete", list_url(server, user, book))
}

/// The body of a note edit.
#[must_use]
#[cfg(test)]
pub fn note_body(note: &str) -> String {
    note_body_if(note, None)
}

/// A note's body that pharos writes only while the annotation's updated
/// time is still `listed` (409 when another reader changed it since); with
/// no time listed, unconditional.
#[must_use]
pub fn note_body_if(note: &str, listed: Option<i64>) -> String {
    let body = ObjectBuilder::new().set("Note", note).build().to_json();
    match (listed, body.strip_suffix('}')) {
        // Written as the integer it is: a JSON number here is an f64.
        (Some(at), Some(open)) => format!("{open},\"IfUpdatedAtMs\":{at}}}"),
        _ => body,
    }
}

/// When a sync ran.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Trigger {
    /// The book was opened.
    Open,
    /// The book was left.
    Leave,
}

impl Trigger {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Leave => "leave",
        }
    }
}

/// How a sync ended, for its log line.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    /// Both sides agree.
    Synced,
    /// Some requests failed or were refused; the next sync tries them again.
    Partial,
    /// The reader is offline: nothing changed.
    Offline,
    /// Pharos could not be asked, or answered with something unreadable.
    Failed,
    /// Not tried: the reason says why.
    Skipped,
}

impl Outcome {
    #[cfg(test)]
    pub const ALL: [Self; 5] = [
        Self::Synced,
        Self::Partial,
        Self::Offline,
        Self::Failed,
        Self::Skipped,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Synced => "synced",
            Self::Partial => "partial",
            Self::Offline => "offline",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
        }
    }
}

/// What a sync did, for its log line.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Tally {
    pub pushed: usize,
    pub pulled: usize,
    /// Taken away here because pharos no longer has them.
    pub removed_here: usize,
    /// Deleted on pharos because this reader no longer has them.
    pub removed_there: usize,
    /// Pushes pharos refused or had no room for.
    pub refused: usize,
    pub failed: usize,
    pub foreign: usize,
    pub conflicts: usize,
    /// Copies on pharos left with a note of their own.
    pub kept_apart: usize,
}

/// The log line of one sync: the book, when it ran, the counts, the outcome
/// and the reason with its value. Never a quote or a note.
#[must_use]
pub fn log_line(
    book: &str,
    trigger: Trigger,
    tally: &Tally,
    outcome: Outcome,
    reason: &str,
) -> String {
    format!(
        "pharos: annotation sync book={book} trigger={} outcome={} pushed={} pulled={} \
         removed={} removed_here={} removed_there={} refused={} failed={} foreign={} \
         conflicts={} kept_apart={} reason={reason}",
        trigger.label(),
        outcome.label(),
        tally.pushed,
        tally.pulled,
        tally.removed_here + tally.removed_there,
        tally.removed_here,
        tally.removed_there,
        tally.refused,
        tally.failed,
        tally.foreign,
        tally.conflicts,
        tally.kept_apart,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(start: (u32, u32), end: (u32, u32), note: &str) -> Mark {
        Mark::Range {
            start,
            end,
            note: note.to_owned(),
        }
    }

    fn held(id: u64, mark: Mark) -> Held {
        let print = fingerprint(mark.note());
        Held {
            id,
            mark,
            copies: Vec::new(),
            stale: Vec::new(),
            prints: BTreeMap::from([(id, print)]),
        }
    }

    fn listed(held: Vec<Held>) -> Listed {
        let total = held.len();
        Listed { held, total }
    }

    fn record(marks: &[&Mark]) -> Record {
        let mut record = Record::new("u1");
        for mark in marks {
            record.keys.insert(mark.key(), fingerprint(mark.note()));
        }
        record
    }

    #[test]
    fn every_mark_goes_up_with_a_kobo_locator_and_comes_back_the_same() {
        let marks = [
            Mark::Bookmark(12),
            Mark::Paragraph(7),
            range((3, 0), (3, 40), "a thought"),
            range((3, 0), (4, 2), ""),
        ];
        for mark in marks {
            let body = kobo_json::parse(&mark.add_body()).unwrap_or(Value::Null);
            let text = |key: &str| body.get(key).and_then(Value::as_str).unwrap_or("");
            assert!(text("Locator").starts_with(PREFIX), "{body:?}");
            let back = Mark::from_server(
                text("Kind"),
                text("Locator"),
                text("EndLocator"),
                text("Note"),
            );
            assert_eq!(back.as_ref(), Some(&mark));
        }
        assert_eq!(
            Mark::Bookmark(12).add_body(),
            r#"{"Kind":"Bookmark","Locator":"kobo:b:12"}"#
        );
    }

    #[test]
    fn a_web_readers_locator_is_not_this_readers() {
        assert_eq!(Mark::from_server("Bookmark", "epubcfi(/6/4)", "", ""), None);
        assert_eq!(
            Mark::from_server("Highlight", "epub1:2:0", "epub1:2:9", ""),
            None
        );
        assert_eq!(Mark::from_server("Bookmark", "kobo:b:x", "", ""), None);
        assert_eq!(
            Mark::from_server("Highlight", "kobo:r:4.0", "kobo:r:3.0", ""),
            None,
            "a reversed range"
        );
        let list = br#"{"Items":[
            {"Id":1,"Kind":"Bookmark","Locator":"kobo:b:5"},
            {"Id":2,"Kind":"Highlight","Locator":"epub1:1:0","EndLocator":"epub1:1:9"},
            {"Id":3,"Kind":"Bookmark","Locator":"kobo:b:5"},
            {"Id":4,"Kind":"Note","Locator":"kobo:r:1.0","EndLocator":"kobo:r:1.4","Note":"n"}
        ],"TotalRecordCount":4}"#;
        let got = parse_list(list).unwrap_or_default();
        let mut first = held(1, Mark::Bookmark(5));
        first.copies.push(3);
        first.prints.insert(3, fingerprint(""));
        assert_eq!(got.held, vec![first, held(4, range((1, 0), (1, 4), "n"))]);
        assert_eq!(
            (got.total, got.foreign()),
            (4, 1),
            "only id 2 is the web reader's"
        );
        assert_eq!(parse_list(b"nope"), None);
    }

    /// Duplicate copies of one mark (two readers pushing at once) are this
    /// app's, every one: none is counted as the web reader's.
    #[test]
    fn duplicate_copies_are_not_counted_as_foreign() {
        let entries = [
            (1, Some(Mark::Bookmark(5))),
            (2, Some(Mark::Bookmark(5))),
            (3, Some(Mark::Bookmark(5))),
            (4, None),
            (5, Some(Mark::Paragraph(2))),
            (6, Some(Mark::Paragraph(2))),
        ];
        let listed = Listed::from_entries(&entries);
        assert_eq!(listed.held.len(), 2);
        assert_eq!((listed.total, listed.foreign()), (6, 1));
    }

    #[test]
    fn never_synced_copies_each_side_to_the_other() {
        let mine = Mark::Bookmark(1);
        let theirs = Mark::Paragraph(2);
        let both = range((5, 0), (5, 9), "same");
        let plan = plan(
            &[mine.clone(), both.clone()],
            &listed(vec![held(10, theirs.clone()), held(11, both.clone())]),
            None,
        );
        assert_eq!(plan.push, vec![mine]);
        assert_eq!(plan.pull, vec![theirs]);
        assert_eq!(plan.agreed, vec![both]);
        assert!(plan.remove_here.is_empty() && plan.remove_there.is_empty());
    }

    /// V1589: a mark in the record and missing from one side was deleted
    /// there, and goes from the other; it is never copied back.
    #[test]
    fn a_deletion_on_either_side_is_carried_to_the_other() {
        let dropped = Mark::Bookmark(1);
        let vanished = Mark::Paragraph(2);
        let kept = Mark::Bookmark(3);
        let last = record(&[&dropped, &vanished, &kept]);
        let plan = plan(
            &[vanished.clone(), kept.clone()],
            &listed(vec![held(10, dropped), held(12, kept.clone())]),
            Some(&last),
        );
        assert_eq!(plan.remove_there, vec![10]);
        assert_eq!(plan.remove_here, vec![vanished]);
        assert!(plan.push.is_empty() && plan.pull.is_empty());
        assert_eq!(plan.agreed, vec![kept]);
    }

    /// Every copy pharos holds of a mark deleted here goes, so none is
    /// pulled back as new once the record no longer has it.
    #[test]
    fn a_deletion_takes_every_copy_pharos_holds() {
        let dropped = Mark::Bookmark(1);
        let mut copies = held(10, dropped.clone());
        copies.copies = vec![11, 14];
        let p = plan(&[], &listed(vec![copies]), Some(&record(&[&dropped])));
        assert_eq!(p.remove_there, vec![10, 11, 14]);
    }

    /// A list read a page at a time: the whole list's count, an id met on
    /// two pages counted once, and the URL asks for one bounded page.
    #[test]
    fn a_list_is_read_a_bounded_page_at_a_time() {
        let one = br#"{"Items":[
            {"Id":1,"Kind":"Bookmark","Locator":"kobo:b:5"},
            {"Id":2,"Kind":"Highlight","Locator":"epub1:1:0","EndLocator":"epub1:1:9"}
        ],"TotalRecordCount":3,"StartIndex":0}"#;
        let two = br#"{"Items":[
            {"Id":2,"Kind":"Highlight","Locator":"epub1:1:0","EndLocator":"epub1:1:9"},
            {"Id":3,"Kind":"Bookmark","Locator":"kobo:b:5"}
        ],"TotalRecordCount":3,"StartIndex":1}"#;
        let first = parse_page(one).unwrap_or_default();
        assert_eq!((first.entries.len(), first.total), (2, 3));
        assert_eq!(first.revision, None, "no revision sent");
        let with = parse_page(br#"{"Items":[],"TotalRecordCount":0,"Revision":"r7"}"#);
        assert_eq!(with.and_then(|page| page.revision).as_deref(), Some("r7"));
        let mut entries = first.entries;
        entries.extend(parse_page(two).unwrap_or_default().entries);
        let listed = Listed::from_entries(&entries);
        assert_eq!((listed.total, listed.foreign()), (3, 1));
        assert_eq!(listed.held[0].ids().collect::<Vec<_>>(), vec![1, 3]);
        let whole = parse_page(br#"{"Items":[{"Id":1}]}"#).unwrap_or_default();
        assert_eq!(whole.total, 1, "no count: the whole list came");
        assert_eq!(
            page_url("https://p.test", "u1", "b1", 50),
            "https://p.test/Users/u1/Items/b1/Annotations?StartIndex=50&Limit=50"
        );
    }

    #[test]
    fn a_note_goes_the_way_it_changed_and_this_reader_wins_a_tie() {
        let before = range((1, 0), (1, 5), "old");
        let last = record(&[&before]);
        let mine = range((1, 0), (1, 5), "mine");
        let p = plan(
            &[mine.clone()],
            &listed(vec![held(9, before.clone())]),
            Some(&last),
        );
        assert_eq!(p.push_notes, vec![(9, mine.clone())]);
        assert_eq!(p.conflicts, 0);
        let theirs = range((1, 0), (1, 5), "theirs");
        let p = plan(
            &[before.clone()],
            &listed(vec![held(9, theirs.clone())]),
            Some(&last),
        );
        assert_eq!(p.pull_notes, vec![theirs.clone()]);
        let p = plan(&[mine.clone()], &listed(vec![held(9, theirs)]), Some(&last));
        assert_eq!((p.push_notes, p.conflicts), (vec![(9, mine)], 1));
    }

    /// A note changed here goes to every copy pharos holds of the mark, and
    /// still does when the first copy took it and another has not yet.
    #[test]
    fn a_note_edited_here_goes_to_every_copy() {
        let before = range((1, 0), (1, 5), "old");
        let mine = range((1, 0), (1, 5), "mine");
        let listed = Listed::from_entries(&[(9, Some(before.clone())), (12, Some(before.clone()))]);
        let p = plan(&[mine.clone()], &listed, Some(&record(&[&before])));
        assert_eq!(p.push_notes, vec![(9, mine.clone()), (12, mine.clone())]);

        // Copy 12 kept the old note when 9 took this reader's, and the
        // record still holds the old one.
        let listed = Listed::from_entries(&[(9, Some(mine.clone())), (12, Some(before.clone()))]);
        assert_eq!(listed.held[0].stale, vec![12]);
        let p = plan(&[mine.clone()], &listed, Some(&record(&[&before])));
        assert_eq!(
            (p.agreed, p.push_notes, p.kept_apart),
            (vec![mine.clone()], vec![(12, mine)], 0)
        );
    }

    /// V1589: another row with the same range and its own note is the
    /// owner's to keep: with no edit here nothing rewrites it.
    #[test]
    fn a_copy_with_its_own_note_is_left_alone_without_an_edit_here() {
        let mine = range((1, 0), (1, 5), "mine");
        let other = range((1, 0), (1, 5), "written elsewhere");
        let listed = Listed::from_entries(&[(9, Some(mine.clone())), (12, Some(other.clone()))]);
        for last in [Some(record(&[&mine])), None] {
            let p = plan(&[mine.clone()], &listed, last.as_ref());
            assert_eq!((p.push_notes, p.kept_apart), (vec![], 1), "{last:?}");
        }
        // The first row changed elsewhere: it is pulled, the other kept.
        let p = plan(
            &[other.clone()],
            &Listed::from_entries(&[(9, Some(mine.clone())), (12, Some(other.clone()))]),
            Some(&record(&[&other])),
        );
        assert_eq!(
            (p.pull_notes, p.push_notes, p.kept_apart),
            (vec![mine.clone()], vec![], 1)
        );
        // Never synced: this reader's note wins the first row only.
        let new = range((1, 0), (1, 5), "never synced");
        let p = plan(&[new.clone()], &listed, None);
        assert_eq!((p.push_notes, p.kept_apart), (vec![(9, new)], 1));
    }

    #[test]
    fn pushes_past_the_servers_cap_are_refused_here() {
        let device: Vec<Mark> = (0..10).map(Mark::Bookmark).collect();
        let mut there = listed(vec![]);
        there.total = SERVER_CAP - 4;
        let p = plan(&device, &there, None);
        assert_eq!((p.push.len(), p.refused), (4, 6));
    }

    #[test]
    fn a_plan_lands_in_the_readers_memory() {
        let mut memory = Memory::default();
        memory.bookmarks.insert(1);
        memory.highlights.insert(2);
        let p = Plan {
            remove_here: vec![Mark::Bookmark(1), Mark::Paragraph(2)],
            pull: vec![Mark::Bookmark(8), range((3, 1), (3, 9), "pulled")],
            ..Plan::default()
        };
        assert_eq!(apply(&mut memory, &p).changed, 4);
        assert!(memory.bookmarks.contains(&8) && !memory.bookmarks.contains(&1));
        assert!(memory.highlights.is_empty());
        let marks = device_marks(&memory);
        assert!(
            marks.contains(&range((3, 1), (3, 9), "pulled")),
            "{marks:?}"
        );
        let notes = Plan {
            pull_notes: vec![range((3, 1), (3, 9), "")],
            ..Plan::default()
        };
        assert_eq!(apply(&mut memory, &notes).changed, 1);
        assert!(device_marks(&memory).contains(&range((3, 1), (3, 9), "")));
        let survived = Memory::decode(&memory.encode());
        assert_eq!(device_marks(&survived), device_marks(&memory));
    }

    /// A pull the reader's memory cannot hold as pharos has it is named,
    /// so the record never says it is here.
    #[test]
    fn a_pull_the_memory_refuses_is_named() {
        let mut memory = Memory::default();
        for id in 1..=u64::try_from(kobo_read::MAX_ANNOTATIONS).unwrap_or(u64::MAX) {
            let at = u32::try_from(id).unwrap_or(u32::MAX);
            memory.annotations.insert(
                id,
                Annotation {
                    id,
                    range: TextRange {
                        start: TextPosition {
                            block: at,
                            offset: 0,
                        },
                        end: TextPosition {
                            block: at,
                            offset: 1,
                        },
                    },
                    note: None,
                },
            );
        }
        let long = "n".repeat(MAX_NOTE_BYTES + 1);
        let p = Plan {
            pull: vec![
                Mark::Bookmark(3),
                range((0, 0), (0, 4), ""),
                range((1, 0), (1, 1), &long),
            ],
            ..Plan::default()
        };
        let applied = apply(&mut memory, &p);
        assert_eq!(applied.changed, 1);
        assert_eq!(applied.refused, vec!["r:0.0-0.4", "r:1.0-1.1"]);
    }

    #[test]
    fn marks_go_and_the_place_stays() {
        let mut memory = Memory {
            within: 7,
            ..Memory::default()
        };
        memory.bookmarks.insert(1);
        memory.highlights.insert(2);
        let bare = without_marks(memory);
        assert!(device_marks(&bare).is_empty());
        assert_eq!(bare.within, 7);
    }

    #[test]
    fn a_record_is_for_one_account_and_reads_back() {
        let mut last = record(&[&Mark::Bookmark(4), &range((1, 0), (1, 2), "n")]);
        let bytes = last.encode();
        assert_eq!(Record::decode(&bytes, "u1"), Some(last.clone()));
        assert_eq!(Record::decode(&bytes, "u2"), None, "another account's");
        assert_eq!(Record::decode(b"garbage", "u1"), None);
        last.keys.clear();
        assert_eq!(Record::decode(&last.encode(), "u1"), Some(last));
        assert_eq!(record_key("AB12").as_deref(), Some("ann-ab12"));
        assert_eq!(record_key("../x"), None);
    }

    #[test]
    fn a_record_written_without_pending_copies_still_loads() {
        let old = b"v1 u1\nb:4 811c9dc5\nr:1.0-1.2 0000abcd\n";
        let loaded = Record::decode(old, "u1").expect("the old format");
        assert_eq!(loaded.keys.get("r:1.0-1.2"), Some(&0xabcd));
        assert_eq!(loaded.keys.len(), 2);
        assert!(loaded.pending.is_empty());
        assert_eq!(loaded.encode(), old);

        let mut owing = loaded;
        owing.pending.insert(
            "r:1.0-1.2".to_owned(),
            BTreeMap::from([(9, 0xabcd), (12, 1)]),
        );
        assert_eq!(Record::decode(&owing.encode(), "u1"), Some(owing));
    }

    /// V1589: a note is written naming the time pharos listed the
    /// annotation at, so it lands only on what was listed.
    #[test]
    fn a_note_names_the_time_its_annotation_was_listed_at() {
        let page = parse_page(
            br#"{"Items":[{"Id":9,"Kind":"Bookmark","Locator":"kobo:b:5","UpdatedAtMs":1766000000123},
                {"Id":10,"Kind":"Bookmark","Locator":"kobo:b:6"}],"TotalRecordCount":2}"#,
        )
        .unwrap_or_default();
        assert_eq!(page.stamps, BTreeMap::from([(9, 1_766_000_000_123)]));
        let body = note_body_if("a \"quoted\" note", page.stamps.get(&9).copied());
        let parsed = kobo_json::parse(&body).unwrap_or(Value::Null);
        assert_eq!(
            parsed.get("Note").and_then(Value::as_str),
            Some("a \"quoted\" note")
        );
        assert!(body.contains("\"IfUpdatedAtMs\":1766000000123"), "{body}");
        assert_eq!(note_body_if("n", None), note_body("n"));
        assert!(!note_body("n").contains("IfUpdatedAtMs"));
    }

    /// V1589: a record with owed copies still reads as a mark baseline
    /// under the rules of an app from before owed copies (each line after
    /// the account a key and an eight-digit fingerprint), so a rollback
    /// keeps the baseline and no deleted mark comes back.
    #[test]
    fn a_record_with_owed_copies_reads_in_an_older_app() {
        fn older_decode(bytes: &[u8], user: &str) -> Option<BTreeMap<String, u32>> {
            let text = std::str::from_utf8(bytes).ok()?;
            let mut lines = text.lines();
            if lines.next()? != format!("v1 {user}") {
                return None;
            }
            let mut keys = BTreeMap::new();
            for line in lines {
                let (key, print) = line.split_once(' ')?;
                keys.insert(key.to_owned(), u32::from_str_radix(print, 16).ok()?);
            }
            Some(keys)
        }
        let mine = range((1, 0), (1, 5), "mine");
        let mut last = record(&[&mine, &Mark::Bookmark(4)]);
        last.pending
            .insert(mine.key(), BTreeMap::from([(12, fingerprint("old"))]));
        let older = older_decode(&last.encode(), "u1").expect("an older app reads it");
        for (key, print) in &last.keys {
            assert_eq!(older.get(key), Some(print));
        }
        // The owed line is a key no mark has: an older plan passes it by.
        let owed_keys: Vec<_> = older
            .keys()
            .filter(|k| !last.keys.contains_key(*k))
            .collect();
        assert_eq!(owed_keys.len(), 1);
        assert!(owed_keys[0].starts_with(OWES), "{owed_keys:?}");
        assert_eq!(Record::decode(&last.encode(), "u1"), Some(last));
    }

    /// V1589: a copy that owes a note but was edited there since (by
    /// another reader on the account) holds a note it did not hold when it
    /// missed ours: it is not owed, and its note is not overwritten.
    #[test]
    fn an_owed_copy_edited_there_since_is_left_alone() {
        let mine = range((1, 0), (1, 5), "mine");
        let mut last = record(&[&mine]);
        last.pending
            .insert(mine.key(), BTreeMap::from([(12, fingerprint("old"))]));
        let listed = Listed::from_entries(&[
            (9, Some(mine.clone())),
            (12, Some(range((1, 0), (1, 5), "edited there"))),
        ]);
        let p = plan(&[mine.clone()], &listed, Some(&last));
        assert!(p.push_notes.is_empty(), "{:?}", p.push_notes);
        assert!(p.owed.is_empty());
        assert_eq!(p.kept_apart, 1);

        // The first copy still owes ours and another was edited there: the
        // first is sent it again, the other left alone and counted.
        let mut first_owes = record(&[&mine]);
        first_owes
            .pending
            .insert(mine.key(), BTreeMap::from([(9, fingerprint("old"))]));
        let listed_first = Listed::from_entries(&[
            (9, Some(range((1, 0), (1, 5), "old"))),
            (12, Some(range((1, 0), (1, 5), "edited elsewhere"))),
        ]);
        let p = plan(&[mine.clone()], &listed_first, Some(&first_owes));
        assert_eq!(p.push_notes, vec![(9, mine.clone())]);
        assert_eq!(p.kept_apart, 1, "the copy left alone is not counted");

        // Still holding the note it held then, it is sent ours again.
        let listed = Listed::from_entries(&[
            (9, Some(mine.clone())),
            (12, Some(range((1, 0), (1, 5), "old"))),
        ]);
        let p = plan(&[mine.clone()], &listed, Some(&last));
        assert_eq!(p.push_notes, vec![(12, mine)]);
    }

    /// V1589: a copy is owed only while pharos lists it without the note.
    #[test]
    fn a_pending_copy_is_dropped_once_gone_or_holding_the_note() {
        let mine = range((1, 0), (1, 5), "mine");
        let other = range((1, 0), (1, 5), "written elsewhere");
        let mut last = record(&[&mine]);
        last.pending.insert(
            mine.key(),
            BTreeMap::from([12, 15, 99].map(|id| (id, fingerprint(other.note())))),
        );
        // 12 holds the note, 15 does not, 99 is gone; 20 was never owed.
        let listed = Listed::from_entries(&[
            (9, Some(mine.clone())),
            (12, Some(mine.clone())),
            (15, Some(other.clone())),
            (20, Some(other)),
        ]);
        let p = plan(&[mine.clone()], &listed, Some(&last));
        assert_eq!(
            p.owed.get(&mine.key()),
            Some(&BTreeMap::from([(15, fingerprint("written elsewhere"))]))
        );
        assert_eq!((p.push_notes, p.kept_apart), (vec![(15, mine)], 1));
    }

    #[test]
    fn the_log_line_counts_and_never_quotes() {
        let tally = Tally {
            pushed: 2,
            pulled: 1,
            removed_here: 1,
            removed_there: 3,
            refused: 1,
            failed: 0,
            foreign: 5,
            conflicts: 0,
            kept_apart: 2,
        };
        assert_eq!(
            log_line(
                "b1",
                Trigger::Leave,
                &tally,
                Outcome::Partial,
                "refused=1 by pharos"
            ),
            "pharos: annotation sync book=b1 trigger=leave outcome=partial pushed=2 pulled=1 \
             removed=4 removed_here=1 removed_there=3 refused=1 failed=0 foreign=5 \
             conflicts=0 kept_apart=2 reason=refused=1 by pharos"
        );
        let labels: Vec<_> = Outcome::ALL.iter().map(|o| o.label()).collect();
        assert_eq!(
            labels,
            ["synced", "partial", "offline", "failed", "skipped"]
        );
    }
}
