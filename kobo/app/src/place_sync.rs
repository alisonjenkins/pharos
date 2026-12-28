//! Where a book was read, told to Pharos and asked of it (FR-105, FR-106).
//!
//! Pharos keeps one place per book and account: a locator it only stores,
//! how far through the book that is, and when it was read. This reader
//! writes `kobo1:<block>:<offset>`, which only a Kobo can turn back into a
//! page. Everything here is plain values; the runtime is touched in
//! `reading.rs`.

use kobo_json::{ObjectBuilder, Value};
use kobo_read::Memory;

/// Places kept to send again, one per book, the newest of each.
pub const MAX_PENDING: usize = 64;
/// Books whose last save and last answer are remembered.
const MAX_NOTES: usize = 64;
/// Fewest milliseconds between two sends for the same book while reading.
pub const EVERY_MS: u64 = 30_000;
/// How far past this reader's own place Pharos's must be to be offered.
pub const AHEAD: f32 = 0.02;
/// The longest locator Pharos takes.
const MAX_LOCATOR: usize = 256;
/// A fraction is kept in ten-thousandths, which keeps the record `Eq`.
const SCALE: f32 = 10_000.0;
/// The furthest a book not at its end goes: one ten-thousandth under the
/// 0.99 where Pharos calls it read, as the body writes it.
pub const UNFINISHED: f32 = 0.9899;

/// A place: where in the book, how far through it, and when it was read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Place {
    pub locator: String,
    /// Ten-thousandths of the way through the book, 0 to 10 000.
    pub basis: u16,
    /// Unix milliseconds on the device; 0 lets Pharos use its own clock.
    pub read_at: u64,
}

impl Place {
    #[must_use]
    pub fn new(locator: String, fraction: f32, read_at: u64) -> Self {
        Self {
            locator,
            basis: to_basis(fraction),
            read_at,
        }
    }

    #[must_use]
    pub fn fraction(&self) -> f32 {
        f32::from(self.basis) / SCALE
    }

    /// The body of `POST /Items/{id}/ReadPosition`.
    #[must_use]
    pub fn body(&self) -> String {
        let mut locator = String::new();
        kobo_json::escape_into(&self.locator, &mut locator);
        format!(
            "{{\"Locator\":{locator},\"Fraction\":{}.{:04},\"ReadAt\":{}}}",
            self.basis / 10_000,
            self.basis % 10_000,
            self.read_at
        )
    }
}

fn to_basis(fraction: f32) -> u16 {
    let clamped = if fraction.is_finite() {
        fraction.clamp(0.0, 1.0)
    } else {
        0.0
    };
    // Between 0 and 10 000, so neither the sign nor the width can be lost.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let basis = (clamped * SCALE).round() as u16;
    basis
}

/// The locator this reader writes for a place.
#[must_use]
pub fn locator(memory: &Memory) -> String {
    format!("kobo1:{}:{}", memory.at, memory.within)
}

/// The block and offset of a locator this reader wrote, `None` for any other
/// kind (another client's, or a malformed one).
#[must_use]
pub fn parse_locator(text: &str) -> Option<(u32, u32)> {
    let rest = text.strip_prefix("kobo1:")?;
    let (at, within) = rest.split_once(':')?;
    Some((at.parse().ok()?, within.parse().ok()?))
}

/// How far through a book the page `number` (from one) of `count` is. The
/// last page of a book with nothing after it is the whole of it: 1.0.
/// Anywhere else it stays under 0.99 as sent ([`UNFINISHED`]), where
/// Pharos calls a book read. A book shown only in part (`truncated`) is never finished.
#[must_use]
pub fn fraction_of(number: usize, count: usize, can_go_forward: bool, truncated: bool) -> f32 {
    if count == 0 {
        return 0.0;
    }
    if !can_go_forward && !truncated {
        return 1.0;
    }
    let before = number.saturating_sub(1).min(count);
    // Page counts are far below the 24 bits an f32 holds exactly.
    #[allow(clippy::cast_precision_loss)]
    let fraction = before as f32 / count as f32;
    fraction.clamp(0.0, UNFINISHED)
}

/// What Pharos answered about a book's place.
#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    pub locator: String,
    pub fraction: f32,
    pub read_at: u64,
    pub played: bool,
    /// `false`: a newer reading, from another device, was kept instead.
    pub stored: bool,
}

/// `None` for an empty answer (204: nothing stored) or one that is not a
/// place.
#[must_use]
pub fn parse_answer(bytes: &[u8]) -> Option<Answer> {
    let reply = kobo_json::parse(std::str::from_utf8(bytes).ok()?).ok()?;
    let fraction = reply.get("Fraction").and_then(Value::as_f64)?;
    let read_at = reply.get("ReadAt").and_then(Value::as_i64)?;
    #[allow(clippy::cast_possible_truncation)]
    Some(Answer {
        locator: reply.get("Locator").and_then(Value::as_str)?.to_owned(),
        fraction: fraction.clamp(0.0, 1.0) as f32,
        read_at: u64::try_from(read_at).ok()?,
        played: reply
            .get("Played")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        stored: reply.get("Stored").and_then(Value::as_bool).unwrap_or(true),
    })
}

/// Whether to offer Pharos's place on an open book: it is clearly further on
/// than this reader's own, it is newer than the last time this reader saved
/// the book, and it was not answered before.
#[must_use]
pub fn worth_offering(answer: &Answer, own: f32, saved_at: u64, answered: u64) -> bool {
    answer.fraction > own + AHEAD && answer.read_at > saved_at && answer.read_at > answered
}

/// A place waiting to be sent again, for the account that read it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Pending {
    /// The account's user id: it is sent only while that account is
    /// signed in, never as another's reading.
    pub user: String,
    pub id: String,
    pub place: Place,
}

/// What this reader remembers of one account's syncing of one book.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Note {
    pub user: String,
    pub id: String,
    /// When this reader last saved the book's place.
    pub saved_at: u64,
    /// The `ReadAt` of the Pharos reading last offered and answered, so it is
    /// not offered again.
    pub answered: u64,
}

/// The places to send again and the notes, kept with the downloaded books.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Ledger {
    pub pending: Vec<Pending>,
    notes: Vec<Note>,
}

impl Ledger {
    /// Keeps `place` for `user`'s `id` to send, replacing an earlier one of
    /// the same book and account. The oldest of the others goes past
    /// [`MAX_PENDING`].
    pub fn queue(&mut self, user: &str, id: &str, place: Place) {
        self.pending
            .retain(|pending| !(pending.user == user && pending.id == id));
        self.pending.push(Pending {
            user: user.to_owned(),
            id: id.to_owned(),
            place,
        });
        if self.pending.len() > MAX_PENDING {
            self.pending.remove(0);
        }
    }

    /// Forgets the place kept for `user`'s `id` if it is still `place`: a
    /// newer one queued meanwhile stays.
    pub fn settle(&mut self, user: &str, id: &str, place: &Place) -> bool {
        let before = self.pending.len();
        self.pending.retain(|pending| {
            !(pending.user == user && pending.id == id && pending.place == *place)
        });
        self.pending.len() != before
    }

    /// `user`'s places waiting to be sent, oldest first.
    pub fn pending_for<'a>(&'a self, user: &'a str) -> impl Iterator<Item = &'a Pending> {
        self.pending
            .iter()
            .filter(move |pending| pending.user == user)
    }

    /// Forgets the oldest note, else the oldest place to send: what goes
    /// first when the record they share with the shelf is over its limit.
    /// `false` when there was nothing to forget.
    pub fn drop_oldest(&mut self) -> bool {
        if !self.notes.is_empty() {
            self.notes.remove(0);
            return true;
        }
        if !self.pending.is_empty() {
            self.pending.remove(0);
            return true;
        }
        false
    }

    #[must_use]
    pub fn note(&self, user: &str, id: &str) -> Option<&Note> {
        self.notes
            .iter()
            .find(|note| note.user == user && note.id == id)
    }

    fn note_mut(&mut self, user: &str, id: &str) -> &mut Note {
        if let Some(at) = self
            .notes
            .iter()
            .position(|note| note.user == user && note.id == id)
        {
            return &mut self.notes[at];
        }
        if self.notes.len() >= MAX_NOTES {
            self.notes.remove(0);
        }
        self.notes.push(Note {
            user: user.to_owned(),
            id: id.to_owned(),
            saved_at: 0,
            answered: 0,
        });
        let last = self.notes.len() - 1;
        &mut self.notes[last]
    }

    pub fn saved(&mut self, user: &str, id: &str, at: u64) {
        self.note_mut(user, id).saved_at = at;
    }

    pub fn answered(&mut self, user: &str, id: &str, read_at: u64) {
        let note = self.note_mut(user, id);
        note.answered = note.answered.max(read_at);
    }

    #[must_use]
    pub fn to_value(&self) -> Value {
        let text = |number: u64| Value::String(number.to_string());
        let pending = self
            .pending
            .iter()
            .map(|pending| {
                ObjectBuilder::new()
                    .set("user", pending.user.as_str())
                    .set("id", pending.id.as_str())
                    .set("locator", pending.place.locator.as_str())
                    .set("basis", pending.place.basis.to_string())
                    .set("at", pending.place.read_at.to_string())
                    .build()
            })
            .collect();
        let notes = self
            .notes
            .iter()
            .map(|note| {
                ObjectBuilder::new()
                    .set("user", note.user.as_str())
                    .set("id", note.id.as_str())
                    .set("saved", text(note.saved_at))
                    .set("answered", text(note.answered))
                    .build()
            })
            .collect();
        ObjectBuilder::new()
            .set("pending", Value::Array(pending))
            .set("notes", Value::Array(notes))
            .build()
    }

    /// Whatever of a record can be read; a bad entry is skipped, since the
    /// ledger only ever saves a retry or a prompt. An entry with no account
    /// is one too: it could only be sent as whoever signed in next.
    #[must_use]
    pub fn from_value(value: &Value) -> Self {
        let mut ledger = Self::default();
        let text =
            |item: &Value, key: &str| item.get(key).and_then(Value::as_str).map(str::to_owned);
        let account = |item: &Value| text(item, "user").filter(|user| !user.is_empty());
        for item in value
            .get("pending")
            .and_then(Value::as_array)
            .unwrap_or_default()
        {
            let place = (|| {
                let locator =
                    text(item, "locator").filter(|l| !l.is_empty() && l.len() <= MAX_LOCATOR)?;
                let basis: u16 = text(item, "basis")?.parse().ok().filter(|b| *b <= 10_000)?;
                Some((
                    account(item)?,
                    text(item, "id")?,
                    Place {
                        locator,
                        basis,
                        read_at: text(item, "at")?.parse().ok()?,
                    },
                ))
            })();
            if let Some((user, id, place)) = place {
                ledger.queue(&user, &id, place);
            }
        }
        for item in value
            .get("notes")
            .and_then(Value::as_array)
            .unwrap_or_default()
        {
            let note = (|| {
                Some((
                    account(item)?,
                    text(item, "id")?,
                    text(item, "saved")?.parse().ok()?,
                    text(item, "answered")?.parse().ok()?,
                ))
            })();
            if let Some((user, id, saved, answered)) = note {
                let note = ledger.note_mut(&user, &id);
                note.saved_at = saved;
                note.answered = answered;
            }
        }
        ledger
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_is_written_as_pharos_wants_it() {
        let place = Place::new("kobo1:7:12".to_owned(), 0.63, 1_700_000_000_123);
        assert_eq!(
            place.body(),
            r#"{"Locator":"kobo1:7:12","Fraction":0.6300,"ReadAt":1700000000123}"#
        );
        assert_eq!(
            Place::new("x".into(), 1.0, 0).body(),
            r#"{"Locator":"x","Fraction":1.0000,"ReadAt":0}"#
        );
        assert_eq!(Place::new("x".into(), 9.0, 0).basis, 10_000);
        assert_eq!(Place::new("x".into(), f32::NAN, 0).basis, 0);
    }

    #[test]
    fn a_locator_round_trips_and_a_stranger_is_not_one() {
        let memory = Memory {
            at: 7,
            within: 12,
            ..Memory::default()
        };
        assert_eq!(parse_locator(&locator(&memory)), Some((7, 12)));
        assert_eq!(parse_locator("epubcfi(/6/4)"), None);
        assert_eq!(parse_locator("kobo1:7"), None);
        assert_eq!(parse_locator("kobo1:a:b"), None);
    }

    #[test]
    fn the_end_is_one_and_only_a_whole_book_ends() {
        assert!((fraction_of(1, 10, true, false)).abs() < f32::EPSILON);
        assert!((fraction_of(5, 10, true, false) - 0.4).abs() < 1e-6);
        assert!((fraction_of(10, 10, false, false) - 1.0).abs() < f32::EPSILON);
        // Not the last page: under the line where Pharos calls it read, as
        // the body writes it too (CR #1626: 199 of 200 sent 0.9900).
        assert!(fraction_of(100, 100, true, false) < 0.99);
        for (number, count) in [(199, 200), (100, 100), (9_999, 10_000)] {
            let sent = Place::new(String::new(), fraction_of(number, count, true, false), 0);
            assert!(sent.basis < 9_900, "{number}/{count}: {}", sent.body());
        }
        // Only part of the book is shown: never finished.
        assert!(fraction_of(10, 10, false, true) < 0.99);
        assert!(fraction_of(1, 0, false, false).abs() < f32::EPSILON);
    }

    #[test]
    fn an_answer_is_read_and_an_empty_one_is_nothing() {
        let answer = parse_answer(
            br#"{"Locator":"kobo1:3:0","Fraction":0.63,"ReadAt":1700000000000,"Played":false,"Stored":false}"#,
        )
        .expect("answer");
        assert_eq!(answer.locator, "kobo1:3:0");
        assert_eq!(answer.read_at, 1_700_000_000_000);
        assert!(!answer.stored && !answer.played);
        assert_eq!(parse_answer(b""), None);
        assert_eq!(parse_answer(b"{}"), None);
    }

    #[test]
    fn only_a_clearly_further_newer_unanswered_place_is_offered() {
        let answer = Answer {
            locator: "kobo1:3:0".to_owned(),
            fraction: 0.63,
            read_at: 5_000,
            played: false,
            stored: true,
        };
        assert!(worth_offering(&answer, 0.40, 1_000, 0));
        assert!(!worth_offering(&answer, 0.62, 1_000, 0), "nearer than 2%");
        assert!(!worth_offering(&answer, 0.40, 5_000, 0), "not newer");
        assert!(!worth_offering(&answer, 0.40, 1_000, 5_000), "answered");
    }

    #[test]
    fn the_ledger_keeps_the_newest_per_book_bounded_and_survives_a_restart() {
        let mut ledger = Ledger::default();
        let place = |n: u64| Place::new(format!("kobo1:{n}:0"), 0.5, n);
        ledger.queue("u", "a", place(1));
        ledger.queue("u", "a", place(2));
        assert_eq!(ledger.pending.len(), 1);
        assert!(!ledger.settle("u", "a", &place(1)), "a newer one stays");
        for n in 0..70 {
            ledger.queue("u", &format!("b{n}"), place(n));
        }
        assert_eq!(ledger.pending.len(), MAX_PENDING);
        assert!(ledger.pending.iter().all(|pending| pending.id != "a"));
        ledger.saved("u", "b69", 9);
        ledger.answered("u", "b69", 4);
        let back = Ledger::from_value(&ledger.to_value());
        assert_eq!(back, ledger);
        assert_eq!(
            back.note("u", "b69")
                .map(|note| (note.saved_at, note.answered)),
            Some((9, 4))
        );
        assert!(back
            .pending
            .last()
            .is_some_and(|last| last.place == place(69)));
        assert!(ledger.settle("u", "b69", &place(69)));
    }

    /// CR #1626 (5068571335): a place kept for one account is never sent,
    /// settled or noted as another's, and an entry of no account is not
    /// read back as anyone's.
    #[test]
    fn a_place_is_kept_for_the_account_that_read_it() {
        let mut ledger = Ledger::default();
        let place = Place::new("kobo1:3:0".to_owned(), 0.5, 7);
        ledger.queue("u1", "a", place.clone());
        assert_eq!(ledger.pending_for("u2").count(), 0);
        assert_eq!(ledger.pending_for("u1").count(), 1);
        assert!(!ledger.settle("u2", "a", &place), "not u2's to settle");
        ledger.queue("u2", "a", place.clone());
        assert_eq!(ledger.pending.len(), 2, "one each");
        ledger.saved("u1", "a", 9);
        assert_eq!(ledger.note("u2", "a"), None);
        let back = Ledger::from_value(&ledger.to_value());
        assert_eq!(back, ledger);
        let stray = kobo_json::parse(
            r#"{"pending":[{"id":"a","locator":"kobo1:1:0","basis":"10","at":"1"}],
                "notes":[{"id":"a","saved":"1","answered":"0"}]}"#,
        )
        .expect("json");
        assert_eq!(Ledger::from_value(&stray), Ledger::default());
    }
}
