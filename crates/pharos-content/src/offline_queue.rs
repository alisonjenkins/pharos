//! The places played without the server, kept on the phone until it can be
//! told (spec 051 FR-101–FR-103, ADR-0167). The queue's rules and text form
//! are `pharos_client::offline_progress`; this file is where the phone keeps
//! it and the loop that sends it.
//!
//! ```text
//! <files>/offline-progress.txt   one tab-separated record per line
//! <files>/offline-user           the user id the signed-in session belongs to
//! ```

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use pharos_client::api::ItemRef;
use pharos_client::offline_progress::{self as op, Next, PendingPlay, PendingPlays, Verdict};
use pharos_client::ClientError;

use super::cache::write_atomic;

/// The queue's file name, beside the sign-in files.
pub const FILE: &str = "offline-progress.txt";
/// The signed-in user's id, remembered so an offline play can be attributed.
pub const USER_FILE: &str = "offline-user";

/// The queue file and the lock that keeps the player's thread and the worker
/// from overwriting each other's read-modify-write.
#[derive(Clone)]
pub struct Store {
    path: PathBuf,
    user_path: PathBuf,
    lock: Arc<Mutex<()>>,
}

impl Store {
    /// The store kept in `dir`.
    pub fn in_dir(dir: &Path) -> Self {
        Self {
            path: dir.join(FILE),
            user_path: dir.join(USER_FILE),
            lock: Arc::default(),
        }
    }

    /// The queue as it is on disk. A missing file is empty; a damaged line
    /// is skipped and logged.
    pub fn read(&self) -> PendingPlays {
        let _g = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        self.read_locked()
    }

    fn read_locked(&self) -> PendingPlays {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => {
                log::warn!("offline progress queue unreadable: kind={:?}", e.kind());
                String::new()
            }
        };
        let (plays, skipped) = PendingPlays::parse(&text);
        if skipped > 0 {
            log::warn!("offline progress queue: skipped_lines={skipped}");
        }
        plays
    }

    /// Re-reads the queue, applies `change` and writes it whole.
    fn update(&self, change: impl FnOnce(&mut PendingPlays)) -> std::io::Result<()> {
        let _g = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        let mut plays = self.read_locked();
        change(&mut plays);
        write_atomic(&self.path, plays.encode().as_bytes())
    }

    /// Keeps `play` (the newest per user and item). A write that fails is
    /// logged: the place stays in `resume.json` on this phone either way.
    pub fn queue(&self, play: PendingPlay) {
        if let Err(e) = self.update(|q| q.queue(play)) {
            log::warn!("offline progress not kept: kind={:?}", e.kind());
        }
    }

    /// Forgets `sent` once the server has answered it.
    fn answered(&self, sent: &PendingPlay) {
        if let Err(e) = self.update(|q| q.answered(sent)) {
            log::warn!("offline progress not forgotten: kind={:?}", e.kind());
        }
    }

    /// The user the last session belonged to, if one was learned.
    pub fn user(&self) -> Option<String> {
        let raw = std::fs::read_to_string(&self.user_path).ok()?;
        let id = raw.trim();
        (!id.is_empty()).then(|| id.to_owned())
    }

    /// Remembers (or, with `None`, forgets) the signed-in user.
    pub fn set_user(&self, user: Option<&str>) {
        let r = match user {
            Some(u) if self.user().as_deref() != Some(u) => {
                write_atomic(&self.user_path, u.as_bytes())
            }
            Some(_) => return,
            None => match std::fs::remove_file(&self.user_path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        };
        if let Err(e) = r {
            log::warn!("offline user not kept: kind={:?}", e.kind());
        }
    }
}

/// What one flush did, for the log.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Flushed {
    /// Answered by the server and forgotten.
    pub done: usize,
    /// Refused for good and forgotten.
    pub refused: usize,
    /// Left for the next reconnect (the flush stopped at the first).
    pub kept: usize,
}

/// Sends `user`'s records oldest first through `send`, and forgets each one
/// the server answered or refused. Stops at the first that must wait, so a
/// server that is down is tried once, not once per record.
pub async fn flush<F, Fut>(store: &Store, user: &str, mut send: F) -> Flushed
where
    F: FnMut(ItemRef, PendingPlay) -> Fut,
    Fut: Future<Output = Result<Verdict, ClientError>>,
{
    let mut out = Flushed::default();
    for play in store.read().for_user(user) {
        let answer = match play.item.parse::<ItemRef>() {
            Ok(id) => send(id, play.clone()).await,
            Err(_) => Err(ClientError::Api {
                kind: "invalid",
                reason: "not an item id".into(),
                trace_id: String::new(),
            }),
        };
        let next = op::next(&answer);
        let label = match &answer {
            Ok(v) => v.label(),
            Err(_) => next.label(),
        };
        log::info!("{}", op::log_line(&play, label));
        match next {
            Next::Done => {
                out.done += 1;
                store.answered(&play);
            }
            Next::Drop => {
                out.refused += 1;
                store.answered(&play);
            }
            Next::Keep => {
                out.kept += 1;
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::testdir::TmpDir;

    fn play(item: &str, at_ms: i64) -> PendingPlay {
        PendingPlay {
            user: "u1".into(),
            item: item.into(),
            position_ms: 61_000,
            finished: false,
            at_ms,
        }
    }

    fn api(kind: &'static str) -> Result<Verdict, ClientError> {
        Err(ClientError::Api {
            kind,
            reason: String::new(),
            trace_id: String::new(),
        })
    }

    fn run<T>(f: impl Future<Output = T>) -> T {
        futures::executor::block_on(f)
    }

    #[test]
    fn a_queued_play_is_on_disk_and_read_by_a_new_store() {
        let d = TmpDir::new("oq-disk");
        let s = Store::in_dir(&d);
        s.queue(play("2", 10));
        s.queue(play("2", 20));
        s.queue(play("3", 5));
        let again = Store::in_dir(&d).read();
        assert_eq!(again.len(), 2, "one record per item");
        let got = again.for_user("u1");
        assert_eq!((got[0].item.as_str(), got[0].at_ms), ("3", 5));
        assert_eq!((got[1].item.as_str(), got[1].at_ms), ("2", 20));
        assert!(Store::in_dir(&d.join("none")).read().is_empty());
    }

    #[test]
    fn the_user_is_kept_and_forgotten() {
        let d = TmpDir::new("oq-user");
        let s = Store::in_dir(&d);
        assert_eq!(s.user(), None);
        s.set_user(Some("abc"));
        assert_eq!(Store::in_dir(&d).user().as_deref(), Some("abc"));
        s.set_user(None);
        assert_eq!(s.user(), None);
        s.set_user(None);
    }

    #[test]
    fn an_answered_record_is_forgotten_oldest_first_and_only_for_the_user() {
        let d = TmpDir::new("oq-answered");
        let s = Store::in_dir(&d);
        s.queue(play("9", 30));
        s.queue(play("8", 10));
        s.queue(PendingPlay {
            user: "u2".into(),
            ..play("7", 20)
        });
        let mut sent = Vec::new();
        let r = run(flush(&s, "u1", |id, p| {
            sent.push((id, p.at_ms));
            async { Ok(Verdict::Kept) }
        }));
        assert_eq!(r.done, 2);
        assert_eq!(sent, [(ItemRef::Real(8), 10), (ItemRef::Real(9), 30)]);
        let left = s.read();
        assert_eq!(left.len(), 1);
        assert_eq!(left.all()[0].user, "u2");
    }

    #[test]
    fn a_refused_record_is_dropped_and_an_unreachable_server_keeps_it() {
        let d = TmpDir::new("oq-refused");
        let s = Store::in_dir(&d);
        s.queue(play("1", 10));
        s.queue(play("2", 20));
        let r = run(flush(&s, "u1", |id, _| async move {
            if id == ItemRef::Real(1) {
                api("notFound")
            } else {
                Err(ClientError::Rpc(capnp::Error::disconnected("gone".into())))
            }
        }));
        assert_eq!(
            r,
            Flushed {
                done: 0,
                refused: 1,
                kept: 1
            }
        );
        let left = s.read();
        assert_eq!(left.len(), 1);
        assert_eq!(left.all()[0].item, "2", "kept for the next reconnect");
    }

    #[test]
    fn a_flush_stops_at_the_first_record_that_must_wait() {
        let d = TmpDir::new("oq-stop");
        let s = Store::in_dir(&d);
        s.queue(play("1", 10));
        s.queue(play("2", 20));
        let mut tries = 0;
        let r = run(flush(&s, "u1", |_, _| {
            tries += 1;
            async { api("unavailable") }
        }));
        assert_eq!((tries, r.kept), (1, 1));
        assert_eq!(s.read().len(), 2);
    }

    #[test]
    fn a_record_queued_while_one_is_on_its_way_survives_its_answer() {
        let d = TmpDir::new("oq-race");
        let s = Store::in_dir(&d);
        s.queue(play("1", 10));
        let during = s.clone();
        let r = run(flush(&s, "u1", |_, _| {
            during.queue(play("1", 50));
            during.queue(play("2", 60));
            async { Ok(Verdict::Older) }
        }));
        assert_eq!(r.done, 1);
        let left = s.read();
        let items: Vec<_> = left.all().iter().map(|p| (&*p.item, p.at_ms)).collect();
        assert_eq!(items, [("1", 50), ("2", 60)]);
    }

    #[test]
    fn a_record_whose_item_does_not_parse_is_dropped_unsent() {
        let d = TmpDir::new("oq-badid");
        let s = Store::in_dir(&d);
        s.queue(play("not-an-id", 10));
        let r = run(flush(&s, "u1", |_, _| async { Ok(Verdict::Kept) }));
        assert_eq!(r.refused, 1);
        assert!(s.read().is_empty());
    }
}
