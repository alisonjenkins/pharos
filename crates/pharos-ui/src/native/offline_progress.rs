//! Places played from a download, kept on the device and sent to the server
//! when it is next reached (spec 051 FR-101–FR-104, ADR-0167). Web and the
//! phone app share this: the queue is text in the platform's small store
//! (localStorage, the app's private files), so it survives the app closing.
//! The rules for the queue and for each answer live in
//! `pharos_client::offline_progress`, which the phone's audio engine uses
//! too.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;

use pharos_client::api::{ItemRef, NativeApi};
use pharos_client::offline_progress::{log_line, next, Next, PendingPlay, PendingPlays, Verdict};
use pharos_client::ClientError;

use super::platform;

/// Where the queue is kept.
pub const KEY: &str = "pharos.offline.progress";

fn load() -> PendingPlays {
    match platform::stored_theme(KEY) {
        Ok(Some(text)) => {
            let (queue, skipped) = PendingPlays::parse(&text);
            if skipped > 0 {
                platform::warn(&format!(
                    "pharos: offline progress queue skipped={skipped} kept={}",
                    queue.len()
                ));
            }
            queue
        }
        Ok(None) => PendingPlays::default(),
        Err(e) => {
            platform::warn(&format!("pharos: offline progress queue read failed: {e}"));
            PendingPlays::default()
        }
    }
}

fn store(queue: &PendingPlays) {
    if let Err(e) = platform::store_theme(KEY, &queue.encode()) {
        platform::warn(&format!(
            "pharos: offline progress queue write failed queue={} error={e}",
            queue.len()
        ));
    }
}

fn now_ms() -> i64 {
    // Whole milliseconds are all `at` carries.
    #[allow(clippy::cast_possible_truncation)]
    let ms = platform::wall_clock_ms() as i64;
    ms
}

/// Notes that `user` reached `position_ms` of `item` from a download, or
/// its end. A place of 0 that is not the end (a reset, a start) is not a
/// place to send and would replace a real one, so it is not kept. `settled`
/// marks a stop or the end rather than a tick: it is logged, and sent at
/// once if the server is there.
pub fn record(user: &str, item: &str, position_ms: u64, finished: bool, settled: bool) {
    if position_ms == 0 && !finished {
        return;
    }
    let play = PendingPlay {
        user: user.to_owned(),
        item: item.to_owned(),
        position_ms,
        finished,
        at_ms: now_ms(),
    };
    let mut queue = load();
    queue.queue(play.clone());
    store(&queue);
    if settled {
        platform::info(&format!(
            "{} queue={}",
            log_line(&play, "queued"),
            queue.len()
        ));
        kick();
    }
}

/// What one flush did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Flushed {
    /// The server answered (kept, finished, older or under the minimum).
    pub answered: usize,
    /// Refused for good and dropped.
    pub dropped: usize,
    /// Left for the next reconnect.
    pub left: usize,
}

/// Sends `user`'s records in `queue`, oldest first, through `send`, until
/// one cannot be delivered (the rest wait behind it, keeping the order).
/// Each answered or refused record is forgotten; every one is logged.
pub async fn flush_with<F, Fut>(queue: &RefCell<PendingPlays>, user: &str, mut send: F) -> Flushed
where
    F: FnMut(ItemRef, PendingPlay) -> Fut,
    Fut: Future<Output = Result<Verdict, ClientError>>,
{
    let mut done = Flushed::default();
    let plays = queue.borrow().for_user(user);
    let total = plays.len();
    for (n, play) in plays.into_iter().enumerate() {
        let Ok(id) = play.item.parse::<ItemRef>() else {
            platform::warn(&log_line(&play, "refused reason=bad_id"));
            queue.borrow_mut().answered(&play);
            done.dropped += 1;
            continue;
        };
        let answer = send(id, play.clone()).await;
        let what = next(&answer);
        match &answer {
            Ok(verdict) => platform::info(&log_line(&play, verdict.label())),
            Err(e) => platform::warn(&format!("{} error={e}", log_line(&play, what.label()))),
        }
        match what {
            Next::Done => {
                queue.borrow_mut().answered(&play);
                done.answered += 1;
            }
            Next::Drop => {
                queue.borrow_mut().answered(&play);
                done.dropped += 1;
            }
            Next::Keep => {
                done.left = total - n;
                break;
            }
        }
    }
    done
}

/// Sends the signed-in user's records through `api` and keeps what is left.
pub async fn flush(api: &NativeApi, user: &str) -> Flushed {
    let before = load();
    let queue = RefCell::new(before.clone());
    let done = flush_with(&queue, user, |id, play| {
        let api = api.clone();
        async move {
            api.record_progress(
                &super::app::call("offline", "progress"),
                id,
                play.position_ms,
                play.finished,
                play.at_ms,
                play.record_id(),
            )
            .await
        }
    })
    .await;
    store(&settle(load(), &before, &queue.into_inner()));
    if done != Flushed::default() {
        platform::info(&format!(
            "pharos: offline progress flushed answered={} dropped={} left={}",
            done.answered, done.dropped, done.left
        ));
    }
    done
}

/// The queue to keep after a flush: the queue as `stored` now (records
/// queued meanwhile included) less each record the flush forgot, from the
/// copy taken `before` it against the copy it left `after`. A record that a
/// newer one replaced meanwhile is not the one forgotten, so the newer stays.
fn settle(mut stored: PendingPlays, before: &PendingPlays, after: &PendingPlays) -> PendingPlays {
    for play in before.all() {
        if !after.all().contains(play) {
            stored.answered(play);
        }
    }
    stored
}

/// One flush at a time: a kick while one is in flight is remembered, not
/// dropped, and runs once more when it ends (that flush sent its earlier copy
/// of the queue, so a record queued meanwhile would otherwise wait).
#[derive(Debug, Default)]
struct Gate {
    in_flight: Cell<bool>,
    again: Cell<bool>,
}

impl Gate {
    /// Whether a kick starts a flush now; when one is in flight it is noted.
    fn start(&self) -> bool {
        if self.in_flight.get() {
            self.again.set(true);
            return false;
        }
        self.in_flight.set(true);
        self.again.set(false);
        true
    }

    /// Ends a flush or a kick that sent nothing: whether a kick came meanwhile.
    fn end(&self) -> bool {
        self.in_flight.set(false);
        self.again.take()
    }
}

thread_local! {
    static KICK: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
    static GATE: Gate = Gate::default();
}

/// Asks the app's flusher to send now, if one is installed.
pub fn kick() {
    let kick = KICK.with(|k| k.borrow().clone());
    if let Some(kick) = kick {
        kick();
    }
}

/// Installs what [`kick`] runs: one flush at a time, for the user signed in
/// now; `refreshed` runs after a flush the server answered, so the home rails
/// fetch again (FR-104).
pub fn install(api: impl Fn() -> Option<NativeApi> + 'static, refreshed: impl Fn() + 'static) {
    let refreshed = Rc::new(refreshed);
    let api = Rc::new(api);
    let run: Rc<dyn Fn()> = Rc::new(move || {
        if !GATE.with(Gate::start) {
            return;
        }
        let (Some(api), Some(user)) = (api(), super::offline_video::last_user()) else {
            GATE.with(Gate::end);
            return;
        };
        if load().for_user(&user).is_empty() {
            GATE.with(Gate::end);
            return;
        }
        let refreshed = Rc::clone(&refreshed);
        platform::spawn_detached(async move {
            let done = flush(&api, &user).await;
            let again = GATE.with(Gate::end);
            if done.answered > 0 {
                refreshed();
            }
            // Once only: the next flush resolves the API and user again, and
            // a server still away leaves the records for a later kick.
            if again {
                kick();
            }
        });
    });
    KICK.with(|k| *k.borrow_mut() = Some(run));
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use futures_util::FutureExt as _;

    /// Drives a flush whose sends answer at once.
    fn now(fut: impl Future<Output = Flushed>) -> Flushed {
        fut.now_or_never().expect("the flush waited")
    }

    fn play(item: &str, at_ms: i64) -> PendingPlay {
        PendingPlay {
            user: "u1".into(),
            item: item.into(),
            position_ms: 90_000,
            finished: false,
            at_ms,
        }
    }

    fn api_err(kind: &'static str) -> ClientError {
        ClientError::Api {
            kind,
            reason: String::new(),
            trace_id: String::new(),
        }
    }

    #[test]
    fn a_kick_during_a_flush_runs_one_more_when_it_ends() {
        let gate = Gate::default();
        assert!(gate.start(), "the first kick flushes");
        assert!(!gate.start(), "one at a time");
        assert!(!gate.start());
        assert!(gate.end(), "the kicks meanwhile ask for one more");
        assert!(gate.start());
        assert!(!gate.end(), "nothing came meanwhile: no loop");
        assert!(gate.start(), "the gate is open again");
    }

    #[test]
    fn records_go_oldest_first_and_answered_ones_are_forgotten() {
        let mut q = PendingPlays::default();
        q.queue(play("2", 20));
        q.queue(play("1", 10));
        let q = RefCell::new(q);
        let mut sent = Vec::new();
        let done = now(flush_with(&q, "u1", |id, _| {
            sent.push(id.to_string());
            async { Ok(Verdict::Kept) }
        }));
        assert_eq!(sent, ["1", "2"]);
        assert_eq!(done.answered, 2);
        assert!(q.borrow().is_empty());
    }

    #[test]
    fn a_record_queued_during_a_flush_is_kept() {
        let mut before = PendingPlays::default();
        before.queue(play("1", 10));
        before.queue(play("2", 20));
        // The flush answered 1 and stopped at 2.
        let mut after = before.clone();
        after.answered(&play("1", 10));
        // Meanwhile 2 was played again and 3 was queued.
        let mut stored = before.clone();
        stored.queue(play("2", 30));
        stored.queue(play("3", 40));
        let kept = settle(stored, &before, &after);
        let items: Vec<_> = kept
            .for_user("u1")
            .into_iter()
            .map(|p| (p.item, p.at_ms))
            .collect();
        assert_eq!(items, [("2".to_owned(), 30), ("3".to_owned(), 40)]);
    }

    #[test]
    fn an_unreachable_server_keeps_the_rest_in_order() {
        let mut q = PendingPlays::default();
        q.queue(play("1", 10));
        q.queue(play("2", 20));
        let q = RefCell::new(q);
        let done = now(flush_with(&q, "u1", |_, _| async {
            Err(api_err("unavailable"))
        }));
        assert_eq!(
            done,
            Flushed {
                answered: 0,
                dropped: 0,
                left: 2
            }
        );
        assert_eq!(q.borrow().len(), 2);
    }

    #[test]
    fn a_refused_record_is_dropped_and_the_next_still_goes() {
        let mut q = PendingPlays::default();
        q.queue(play("1", 10));
        q.queue(play("2", 20));
        q.queue(PendingPlay {
            user: "u2".into(),
            ..play("3", 5)
        });
        let q = RefCell::new(q);
        let done = now(flush_with(&q, "u1", |id, _| async move {
            if id.to_string() == "1" {
                Err(api_err("notFound"))
            } else {
                Ok(Verdict::Older)
            }
        }));
        assert_eq!(
            done,
            Flushed {
                answered: 1,
                dropped: 1,
                left: 0
            }
        );
        // Another user's record waits for them.
        assert_eq!(q.borrow().for_user("u2").len(), 1);
        assert_eq!(q.borrow().len(), 1);
    }
}
