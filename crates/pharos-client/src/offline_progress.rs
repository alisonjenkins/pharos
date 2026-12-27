//! Places played from a download while the server could not be told (spec
//! 051 FR-101–FR-103, ADR-0167): the device-side record every client keeps
//! (web, phone app, phone audio engine) and the rule for what to do with each
//! answer. Kept as plain lines, so each platform stores the text wherever it
//! keeps small state and no serialisation crate is needed here.

use std::fmt;

use crate::ClientError;

/// The most records kept. Past it the oldest goes: a lost record costs one
/// resume point, an unbounded queue costs storage on a phone.
pub const MAX_PENDING: usize = 200;

/// One place played without the server: what a stop would have told it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPlay {
    /// The signed-in user it was played as. Sent only while that user is
    /// signed in again, so one account's place never lands on another's.
    pub user: String,
    /// The item's wire id.
    pub item: String,
    pub position_ms: u64,
    /// The device saw the end.
    pub finished: bool,
    /// When it was played: unix ms on this device's clock.
    pub at_ms: i64,
}

impl PendingPlay {
    /// The record's id for `recordProgress`: a hash of everything it holds,
    /// so every send of one record (a retry after a lost answer, on any
    /// connection) carries the same id with nothing more to store, and two
    /// records differ unless they are the same play. FNV-1a, fixed here so
    /// an app update between two sends keeps the id. Never 0, which means
    /// "no id" on the wire.
    pub fn record_id(&self) -> u64 {
        const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
        const PRIME: u64 = 0x0000_0100_0000_01b3;
        let hash = self
            .line()
            .bytes()
            .fold(OFFSET, |h, b| (h ^ u64::from(b)).wrapping_mul(PRIME));
        hash.max(1)
    }

    fn line(&self) -> String {
        format!(
            "{}\t{}\t{}\t{}\t{}",
            self.user,
            self.item,
            self.position_ms,
            u8::from(self.finished),
            self.at_ms
        )
    }

    fn parse_line(line: &str) -> Option<Self> {
        let mut f = line.split('\t');
        let user = f.next()?.to_owned();
        let item = f.next()?.to_owned();
        let position_ms = f.next()?.parse().ok()?;
        let finished = match f.next()? {
            "0" => false,
            "1" => true,
            _ => return None,
        };
        let at_ms = f.next()?.parse().ok()?;
        if f.next().is_some() || user.is_empty() || item.is_empty() {
            return None;
        }
        Some(Self {
            user,
            item,
            position_ms,
            finished,
            at_ms,
        })
    }
}

/// The records waiting for the server, at most one per user and item.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PendingPlays(Vec<PendingPlay>);

impl PendingPlays {
    /// The queue as kept. A line that does not read is skipped and counted,
    /// so one damaged record never loses the rest.
    pub fn parse(text: &str) -> (Self, usize) {
        let mut plays = Self::default();
        let mut skipped = 0;
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            match PendingPlay::parse_line(line) {
                Some(play) => plays.queue(play),
                None => skipped += 1,
            }
        }
        (plays, skipped)
    }

    /// The queue as text for [`Self::parse`].
    pub fn encode(&self) -> String {
        let mut out = String::new();
        for play in &self.0 {
            out.push_str(&play.line());
            out.push('\n');
        }
        out
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Keeps `play`, replacing an older record of the same item for the same
    /// user; a record older than the one held is ignored. Drops the oldest
    /// past [`MAX_PENDING`].
    pub fn queue(&mut self, play: PendingPlay) {
        if let Some(held) = self
            .0
            .iter_mut()
            .find(|p| p.user == play.user && p.item == play.item)
        {
            if play.at_ms >= held.at_ms {
                *held = play;
            }
        } else {
            self.0.push(play);
        }
        self.0.sort_by_key(|p| p.at_ms);
        while self.0.len() > MAX_PENDING {
            self.0.remove(0);
        }
    }

    /// Every record, oldest first.
    pub fn all(&self) -> &[PendingPlay] {
        &self.0
    }

    /// `user`'s records, oldest first: the order they are sent in (FR-102).
    pub fn for_user(&self, user: &str) -> Vec<PendingPlay> {
        self.0.iter().filter(|p| p.user == user).cloned().collect()
    }

    /// Forgets `sent` once the server has answered it, unless a newer record
    /// of the item replaced it while it was on its way.
    pub fn answered(&mut self, sent: &PendingPlay) {
        self.0.retain(|p| p != sent);
    }
}

/// What the server did with a record; mirrors the server's
/// `pharos_offline_progress_total{outcome}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Kept,
    Finished,
    Older,
    BelowMinimum,
    /// The server had already stored this very record (schema 62).
    Repeat,
}

impl Verdict {
    pub const fn label(self) -> &'static str {
        match self {
            Verdict::Kept => "kept",
            Verdict::Finished => "finished",
            Verdict::Older => "older",
            Verdict::BelowMinimum => "below_minimum",
            Verdict::Repeat => "repeat",
        }
    }
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// What to do with a record after one try at sending it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    /// The server answered: forget it.
    Done,
    /// The server refused it for good (item gone or hidden, a book, a bad
    /// id): forget it, never retry (FR-103).
    Drop,
    /// Not reached, not signed in, or the server is older than this method:
    /// keep it for the next reconnect.
    Keep,
}

impl Next {
    pub const fn label(self) -> &'static str {
        match self {
            Next::Done => "done",
            Next::Drop => "refused",
            Next::Keep => "kept_for_later",
        }
    }
}

/// [`Next`] for one answer.
pub fn next(answer: &Result<Verdict, ClientError>) -> Next {
    match answer {
        Ok(_) => Next::Done,
        // Includes an older server that does not know the method yet: the
        // record waits for the upgrade, bounded by MAX_PENDING.
        Err(ClientError::Rpc(_)) => Next::Keep,
        Err(ClientError::Api { kind, .. }) => {
            if matches!(*kind, "unavailable" | "limit" | "revoked") {
                Next::Keep
            } else {
                Next::Drop
            }
        }
    }
}

/// The client log line for one record (spec 051 §Signal): its item, when it
/// was played, its id (the server's `offline progress` line carries the same
/// `record_id`, so the two join), and the verdict or what is done with it.
pub fn log_line(play: &PendingPlay, verdict: &str) -> String {
    format!(
        "pharos: offline progress item={} at={} position_ms={} finished={} record_id={} verdict={verdict}",
        play.item,
        play.at_ms,
        play.position_ms,
        play.finished,
        play.record_id()
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn play(item: &str, at_ms: i64) -> PendingPlay {
        PendingPlay {
            user: "u1".into(),
            item: item.into(),
            position_ms: 61_000,
            finished: false,
            at_ms,
        }
    }

    #[test]
    fn the_log_line_names_the_record_id_the_server_logs() {
        let a = play("a", 10);
        assert!(log_line(&a, "repeat")
            .ends_with(&format!("record_id={} verdict=repeat", a.record_id())));
    }

    #[test]
    fn a_record_keeps_its_id_and_another_record_has_its_own() {
        let a = play("a", 10);
        // Fixed: a change to the hash would give an unsent record a new id
        // across an app update, and its retry would count twice.
        assert_eq!(a.record_id(), 0x00d4_241a_4768_ba5c);
        let (back, _) = PendingPlays::parse(&PendingPlays(vec![a.clone()]).encode());
        assert_eq!(back.all()[0].record_id(), a.record_id());
        for other in [
            play("b", 10),
            play("a", 11),
            PendingPlay {
                finished: true,
                ..play("a", 10)
            },
            PendingPlay {
                position_ms: 61_001,
                ..play("a", 10)
            },
            PendingPlay {
                user: "u2".into(),
                ..play("a", 10)
            },
        ] {
            assert_ne!(other.record_id(), a.record_id(), "{other:?}");
            assert_ne!(other.record_id(), 0);
        }
    }

    #[test]
    fn the_queue_reads_back_what_it_wrote() {
        let mut q = PendingPlays::default();
        q.queue(play("b", 20));
        q.queue(PendingPlay {
            finished: true,
            ..play("a", 10)
        });
        let (back, skipped) = PendingPlays::parse(&q.encode());
        assert_eq!(skipped, 0);
        assert_eq!(back, q);
    }

    #[test]
    fn a_damaged_line_costs_only_itself() {
        let (q, skipped) = PendingPlays::parse("u1\ta\t5\t0\t10\nnonsense\nu1\tb\tx\t0\t1\n");
        assert_eq!(skipped, 2);
        assert_eq!(q.len(), 1);
    }

    #[test]
    fn records_go_oldest_first_and_only_for_their_user() {
        let mut q = PendingPlays::default();
        q.queue(play("late", 30));
        q.queue(play("early", 10));
        q.queue(PendingPlay {
            user: "u2".into(),
            ..play("theirs", 20)
        });
        let items: Vec<_> = q.for_user("u1").into_iter().map(|p| p.item).collect();
        assert_eq!(items, ["early", "late"]);
    }

    #[test]
    fn a_newer_record_replaces_and_an_older_one_does_not() {
        let mut q = PendingPlays::default();
        q.queue(play("a", 20));
        q.queue(play("a", 10));
        assert_eq!(q.for_user("u1")[0].at_ms, 20);
        q.queue(play("a", 30));
        assert_eq!(q.len(), 1);
        assert_eq!(q.for_user("u1")[0].at_ms, 30);
    }

    #[test]
    fn an_answer_does_not_forget_a_record_that_replaced_it() {
        let mut q = PendingPlays::default();
        let sent = play("a", 10);
        q.queue(sent.clone());
        q.queue(play("a", 20));
        q.answered(&sent);
        assert_eq!(q.len(), 1);
        q.answered(&play("a", 20));
        assert!(q.is_empty());
    }

    #[test]
    fn the_queue_is_bounded() {
        let mut q = PendingPlays::default();
        for n in 0..(MAX_PENDING as i64 + 5) {
            q.queue(play(&format!("i{n}"), n));
        }
        assert_eq!(q.len(), MAX_PENDING);
        assert_eq!(q.for_user("u1")[0].item, "i5");
    }

    #[test]
    fn refusals_drop_and_outages_keep() {
        let api = |kind| {
            Err(ClientError::Api {
                kind,
                reason: String::new(),
                trace_id: String::new(),
            })
        };
        assert_eq!(next(&Ok(Verdict::Older)), Next::Done);
        assert_eq!(next(&api("notFound")), Next::Drop);
        assert_eq!(next(&api("invalid")), Next::Drop);
        assert_eq!(next(&api("unavailable")), Next::Keep);
        assert_eq!(next(&api("revoked")), Next::Keep);
        let gone = capnp::Error::disconnected("gone".into());
        assert_eq!(next(&Err(ClientError::Rpc(gone))), Next::Keep);
    }
}
