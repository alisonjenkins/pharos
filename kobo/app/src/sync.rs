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
    pub id: u64,
    pub mark: Mark,
}

/// What pharos listed: the marks this app wrote, and how many it holds in
/// all (the web reader's included).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Listed {
    pub held: Vec<Held>,
    pub total: usize,
}

impl Listed {
    /// The annotations pharos holds that are not this app's.
    #[must_use]
    pub fn foreign(&self) -> usize {
        self.total.saturating_sub(self.held.len())
    }
}

/// Reads pharos's list. `None` when it is not one.
#[must_use]
pub fn parse_list(bytes: &[u8]) -> Option<Listed> {
    let reply = kobo_json::parse(std::str::from_utf8(bytes).ok()?).ok()?;
    let items = reply.get("Items").and_then(Value::as_array)?;
    let text = |item: &Value, key: &str| {
        item.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let mut held: Vec<Held> = Vec::new();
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
        // A second copy of one mark (two readers pushing at once) is left as
        // it is: the first is the one kept in step.
        if let Some(mark) = mark {
            if !held.iter().any(|h| h.mark.key() == mark.key()) {
                held.push(Held { id, mark });
            }
        }
    }
    Some(Listed {
        held,
        total: items.len(),
    })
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
/// each mark's key and its note's fingerprint.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Record {
    pub user: String,
    pub keys: BTreeMap<String, u32>,
}

impl Record {
    #[must_use]
    pub fn new(user: &str) -> Self {
        Self {
            user: user.to_owned(),
            keys: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut text = format!("v1 {}\n", self.user);
        for (key, print) in &self.keys {
            text.push_str(&format!("{key} {print:08x}\n"));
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
        for line in lines.take(MAX_MARKS) {
            let (key, print) = line.split_once(' ')?;
            record
                .keys
                .insert(key.to_owned(), u32::from_str_radix(print, 16).ok()?);
        }
        Some(record)
    }
}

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
                if mine == theirs {
                    plan.agreed.push((*mark).clone());
                } else if last == Some(fingerprint(mine)) {
                    plan.pull_notes.push(held.mark.clone());
                } else {
                    if last != Some(fingerprint(theirs)) {
                        plan.conflicts += 1;
                    }
                    plan.push_notes.push((held.id, (*mark).clone()));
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
        if was(key).is_some() {
            plan.remove_there.push(held.id);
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

/// Puts `plan`'s changes for this reader into `memory`: marks pulled, notes
/// taken, marks deleted on pharos taken away. Returns how many changed.
pub fn apply(memory: &mut Memory, plan: &Plan) -> usize {
    let mut changed = 0;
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
        changed += usize::from(gone);
    }
    for mark in plan.pull.iter().chain(&plan.pull_notes) {
        let note = (!mark.note().is_empty())
            .then(|| mark.note().to_owned())
            .filter(|note| note.len() <= MAX_NOTE_BYTES);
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
                    false
                }
            }
        };
        changed += usize::from(took);
    }
    changed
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
pub fn note_body(note: &str) -> String {
    ObjectBuilder::new().set("Note", note).build().to_json()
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
         conflicts={} reason={reason}",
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
        Held { id, mark }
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
        assert_eq!(
            got.held,
            vec![
                held(1, Mark::Bookmark(5)),
                held(4, range((1, 0), (1, 4), "n"))
            ]
        );
        assert_eq!((got.total, got.foreign()), (4, 2));
        assert_eq!(parse_list(b"nope"), None);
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
        assert_eq!(apply(&mut memory, &p), 4);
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
        assert_eq!(apply(&mut memory, &notes), 1);
        assert!(device_marks(&memory).contains(&range((3, 1), (3, 9), "")));
        let survived = Memory::decode(&memory.encode());
        assert_eq!(device_marks(&survived), device_marks(&memory));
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
             conflicts=0 reason=refused=1 by pharos"
        );
        let labels: Vec<_> = Outcome::ALL.iter().map(|o| o.label()).collect();
        assert_eq!(
            labels,
            ["synced", "partial", "offline", "failed", "skipped"]
        );
    }
}
