//! Gapless songs on the phone's own player (B1545, V1545, ADR 0161).
//!
//! A song used to hand over only once it completed: `onCompletion` asked
//! the queue for the next song, looked it up and prepared a fresh
//! `MediaPlayer` while nothing played. Now, once a song has started, the
//! next one is prepared on a second player and chained with
//! `setNextMediaPlayer`, so Android starts it the moment the first ends.
//! `onCompletion` then only promotes the chained player to the current one.
//!
//! Lock order: the state lock, then [`NEXT`]; never the other way round.

use std::sync::{Mutex, MutexGuard};

use super::*;

/// Why the song after this one is not chained. It then plays after a cut,
/// as before. Labels are stable, for log queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// A book's part: parts start where they stopped, not at 0.
    Book,
    /// The queue ends with this song.
    EndOfQueue,
    /// A built-in test tone, not a library song.
    TestEntry,
    /// The next song starts where it stopped, not at 0.
    SavedPosition,
    /// Not on the phone and the server cannot be reached.
    Offline,
}

impl Refusal {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Refusal::Book => "book",
            Refusal::EndOfQueue => "end_of_queue",
            Refusal::TestEntry => "test_entry",
            Refusal::SavedPosition => "saved_position",
            Refusal::Offline => "offline",
        }
    }
}

/// Where the song after `current` comes from: the queue's next row, the
/// library's play queue for a song played alone, or nowhere. Mirrors
/// `skip(1, false)` so the chained song is the one a cut would have played.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum After {
    /// The row at this index of the queue.
    Queued(usize),
    /// A song played alone: ask the library what follows it.
    Library,
}

pub(crate) fn after(current: &Item, queue: &[Item]) -> Result<After, Refusal> {
    if !current.book.is_empty() {
        return Err(Refusal::Book);
    }
    if fixture::playable(&current.id).is_some() {
        return Err(Refusal::TestEntry);
    }
    if queue.len() <= 1 {
        return Ok(After::Library);
    }
    let at = queue.iter().position(|i| i.id == current.id).unwrap_or(0);
    let next = at + 1;
    if next >= queue.len() {
        return Err(Refusal::EndOfQueue);
    }
    if !queue[next].book.is_empty() {
        return Err(Refusal::Book);
    }
    Ok(After::Queued(next))
}

/// The song prepared after the current one.
struct Chained {
    item: Item,
    /// The queue to hold once it plays.
    queue: Vec<Item>,
    player: GlobalRef,
    /// The current player it follows.
    after: GlobalRef,
    /// Prepared and passed to `after.setNextMediaPlayer`.
    linked: bool,
    /// The queue revision it was chosen from.
    queue_gen: u64,
    /// Kept through a queue change without knowing whether Android started
    /// it: its link could not be cut, or its play state could not be read.
    /// Promotion checks whether it plays before trusting the link.
    unsure: bool,
}

static NEXT: Mutex<Option<Chained>> = Mutex::new(None);

/// Bumped, under the state lock, whenever the queue is replaced: a worker
/// that read an older queue must not chain a song from it.
static QUEUE_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The queue was replaced. Call with the state lock held.
pub(crate) fn queue_changed() {
    QUEUE_GEN.fetch_add(1, Ordering::SeqCst);
}

fn next_lock() -> R<MutexGuard<'static, Option<Chained>>> {
    NEXT.lock().map_err(|_| "gapless mutex poisoned".to_owned())
}

fn release(env: &mut Env, player: &GlobalRef) {
    let _ = env.call_method(
        player.as_obj(),
        jni::jni_str!("release"),
        jni::jni_sig!("()V"),
        &[],
    );
    let _ = take_exception(env);
}

fn same(env: &mut Env, a: &GlobalRef, b: &JObject) -> R<bool> {
    env.is_same_object(a.as_obj(), b)
        .map_err(jerr("is_same_object"))
}

/// Lets the chained song go, if any: the current player is being replaced
/// or stopped, so it is released without unlinking.
pub(crate) fn drop_next(env: &mut Env, why: &str) -> R<()> {
    let taken = next_lock()?.take();
    if let Some(c) = taken {
        release(env, &c.player);
        log(&format!("gapless dropped id={} reason={why}", c.item.id));
    }
    Ok(())
}

/// [`drop_next`] while the current player plays on: it is unlinked first,
/// so Android does not start the dropped player at the end.
pub(crate) fn unlink_next(env: &mut Env, why: &str) -> R<()> {
    let taken = next_lock()?.take();
    if let Some(c) = taken {
        if c.linked {
            let _ = env.call_method(
                c.after.as_obj(),
                jni::jni_str!("setNextMediaPlayer"),
                jni::jni_sig!("(Landroid/media/MediaPlayer;)V"),
                &[JValue::Object(&JObject::null())],
            );
            let _ = take_exception(env);
        }
        release(env, &c.player);
        log(&format!("gapless dropped id={} reason={why}", c.item.id));
    }
    Ok(())
}

/// Whether a chained song must stay when the queue changes: Android
/// already started it (the one before completed natively), so releasing
/// it would cut it off; its promotion then keeps the new queue.
fn keep_on_queue_change(linked: bool, playing: bool) -> bool {
    linked && playing
}

/// The queue was replaced: unlink and drop the chained song, unless
/// Android already started it. Call with the state lock held.
///
/// The link is cut first, so Android can no longer start the song on its
/// own; only then is it asked whether it plays. A song that started before
/// the cut stays (it is still the linked one its promotion expects), and
/// one that did not is released, with no window in which it could start
/// between the check and the release.
pub(crate) fn unlink_unless_started(env: &mut Env) -> R<()> {
    let mut next = next_lock()?;
    let Some(c) = next.as_mut() else {
        return Ok(());
    };
    let verdict = cancel_chain(&mut JniChain {
        env: &mut *env,
        chained: c,
    });
    let why = match verdict {
        Cancel::Release => None,
        Cancel::Started => Some("already_started"),
        Cancel::Unsure(why) => {
            c.unsure = true;
            Some(why)
        }
    };
    if let Some(why) = why {
        log(&format!(
            "gapless kept id={} reason={why} queue=new",
            c.item.id
        ));
        return Ok(());
    }
    let Some(c) = next.take() else {
        return Ok(());
    };
    drop(next);
    release(env, &c.player);
    log(&format!(
        "gapless dropped id={} reason=queue_changed",
        c.item.id
    ));
    Ok(())
}

/// The two calls a queue change makes on a chained song, so their order
/// can be tested without Android. `Err` means the call failed, so the
/// answer is unknown.
trait Chain {
    fn linked(&self) -> bool;
    /// Cuts `after.setNextMediaPlayer`: Android can no longer start it.
    fn unlink(&mut self) -> Result<(), ()>;
    fn is_playing(&mut self) -> Result<bool, ()>;
}

/// What a queue change does with a chained song.
#[derive(Debug, PartialEq, Eq)]
enum Cancel {
    /// Not started and no longer linked: safe to release.
    Release,
    /// Android started it before the cut: keep it.
    Started,
    /// Its link or play state is unknown, for the reason given. It is kept,
    /// because releasing a player Android may still start, or already
    /// plays, would cut the music off; [`at_end`] settles it.
    Unsure(&'static str),
}

/// What promotion does with an [`Cancel::Unsure`] song once the song
/// before it completes, from whether it plays then.
#[derive(Debug, PartialEq, Eq)]
enum AtEnd {
    /// It plays: Android started it, so it becomes the current song.
    Promote,
    /// It does not play: the cut held, so it is let go and the new queue
    /// moves on as usual.
    Drop,
    /// Still unknown: start it (a no-op if it already plays), so the music
    /// goes on and the app's state matches the player.
    Start,
}

fn at_end(playing: Result<bool, ()>) -> AtEnd {
    match playing {
        Ok(true) => AtEnd::Promote,
        Ok(false) => AtEnd::Drop,
        Err(()) => AtEnd::Start,
    }
}

/// Unlinks first, then asks whether the song started before the cut.
fn cancel_chain(chain: &mut impl Chain) -> Cancel {
    if !chain.linked() {
        return Cancel::Release;
    }
    if chain.unlink().is_err() {
        return Cancel::Unsure("unlink_failed");
    }
    match chain.is_playing() {
        Ok(playing) if keep_on_queue_change(true, playing) => Cancel::Started,
        Ok(_) => Cancel::Release,
        Err(()) => Cancel::Unsure("playing_unknown"),
    }
}

struct JniChain<'a, 'e> {
    env: &'a mut Env<'e>,
    chained: &'a Chained,
}

impl Chain for JniChain<'_, '_> {
    fn linked(&self) -> bool {
        self.chained.linked
    }

    fn unlink(&mut self) -> Result<(), ()> {
        let cut = self.env.call_method(
            self.chained.after.as_obj(),
            jni::jni_str!("setNextMediaPlayer"),
            jni::jni_sig!("(Landroid/media/MediaPlayer;)V"),
            &[JValue::Object(&JObject::null())],
        );
        let thrown = take_exception(self.env);
        if cut.is_err() || !thrown.is_empty() {
            return Err(());
        }
        Ok(())
    }

    fn is_playing(&mut self) -> Result<bool, ()> {
        let playing = self
            .env
            .call_method(
                self.chained.player.as_obj(),
                jni::jni_str!("isPlaying"),
                jni::jni_sig!("()Z"),
                &[],
            )
            .and_then(|v| v.z());
        let thrown = take_exception(self.env);
        match playing {
            Ok(p) if thrown.is_empty() => Ok(p),
            _ => Err(()),
        }
    }
}

/// Sets `v` as is on the chained player, for a focus duck or unduck.
pub(crate) fn set_volume_next(env: &mut Env, v: f32) -> R<()> {
    let player = next_lock()?.as_ref().map(|c| c.player.clone());
    match player {
        Some(p) => env
            .call_method(
                p.as_obj(),
                jni::jni_str!("setVolume"),
                jni::jni_sig!("(FF)V"),
                &[JValue::Float(v), JValue::Float(v)],
            )
            .map(|_| ())
            .map_err(jerr("setVolume next")),
        None => Ok(()),
    }
}

/// Sets the volume on the chained player too, so it starts at the level
/// the current one plays at.
pub(crate) fn apply_volume_next(env: &mut Env) -> R<()> {
    let player = next_lock()?.as_ref().map(|c| c.player.clone());
    match player {
        Some(p) => apply_volume(env, p.as_obj()),
        None => Ok(()),
    }
}

/// The current song started: prepare the one after it on a worker, as the
/// library may need the network.
pub(crate) fn prepare_after() -> R<()> {
    let ahead = {
        let guard = state_lock()?;
        let Some(st) = guard.as_ref() else {
            return Ok(());
        };
        match (st.player.clone(), st.current.clone()) {
            (Some(p), Some(c)) => Some((p, c, st.queue.clone(), QUEUE_GEN.load(Ordering::SeqCst))),
            _ => None,
        }
    };
    let Some((after_player, current, queue, queue_gen)) = ahead else {
        return Ok(());
    };
    if next_lock()?.is_some() {
        return Ok(());
    }
    let gen = PLAY_GEN.load(Ordering::SeqCst);
    on_worker("gapless", move |env| {
        prepare_next(env, after_player, current, queue, (gen, queue_gen))
    })
}

fn prepare_next(
    env: &mut Env,
    after_player: GlobalRef,
    current: Item,
    queue: Vec<Item>,
    (gen, queue_gen): (u64, u64),
) -> R<()> {
    let refused = |why: Refusal| {
        log(&format!(
            "gapless skipped id={} reason={}",
            current.id,
            why.label()
        ));
        Ok(())
    };
    let lib = LIBRARY.get().ok_or("library not connected")?;
    let (id, queue) = match after(&current, &queue) {
        Ok(After::Queued(at)) => (queue[at].id.clone(), queue),
        Ok(After::Library) => match lib.play_queue(&current.id).into_iter().next() {
            Some(id) => {
                let queue = queue_for(&id);
                (id, queue)
            }
            None => return refused(Refusal::EndOfQueue),
        },
        Err(why) => return refused(why),
    };
    if resume::saved_ms(&id).is_some() {
        return refused(Refusal::SavedPosition);
    }
    let (item, source) = if let Some(path) = lib.local_path(&id) {
        let item = cached_item(&queue, &id, || lib.node(&id).ok().map(Item::of_node));
        (item, path.to_string_lossy().into_owned())
    } else if content::server_unreachable() {
        return refused(Refusal::Offline);
    } else {
        let node = lib
            .node(&id)
            .map_err(|e| format!("gapless node {id}: {}", e.redacted()))?;
        let url = node
            .stream_url
            .clone()
            .ok_or_else(|| format!("gapless node {id} has no stream"))?;
        (Item::of_node(node), url)
    };
    if !item.book.is_empty() {
        return refused(Refusal::Book);
    }
    if !is_current(gen) {
        log(&format!(
            "gapless dropped id={id} reason=superseded before preparing"
        ));
        return Ok(());
    }
    // Recorded before it prepares: `onPrepared` only links the player
    // `NEXT` holds, and it may run as soon as preparing starts.
    let player = unprepared_player(env, &item.id, &source)?;
    let guard = state_lock()?;
    let player_same = match guard.as_ref().and_then(|s| s.player.clone()) {
        Some(p) => same(env, &p, after_player.as_obj())? && is_current(gen),
        None => false,
    };
    let queue_same = QUEUE_GEN.load(Ordering::SeqCst) == queue_gen;
    let mut next = next_lock()?;
    let stale = stale_reason(player_same, queue_same, next.is_some());
    if let Some(why) = stale {
        drop(next);
        drop(guard);
        release(env, &player);
        log(&format!("gapless dropped id={id} reason={why}"));
        return Ok(());
    }
    log(&format!(
        "gapless prepare id={id} after={} local={}",
        current.id,
        !source.starts_with("http")
    ));
    let id = item.id.clone();
    *next = Some(Chained {
        item,
        queue,
        player: player.clone(),
        after: after_player,
        linked: false,
        queue_gen,
        unsure: false,
    });
    drop(next);
    drop(guard);
    if let Err(e) = prepare_async(env, player.as_obj()) {
        let mut next = next_lock()?;
        let ours = match next.as_ref() {
            Some(c) => same(env, &c.player, player.as_obj())?,
            None => false,
        };
        if ours {
            next.take();
        }
        drop(next);
        release(env, &player);
        log(&format!("gapless dropped id={id} reason=prepare_failed"));
        return Err(e);
    }
    Ok(())
}

/// The queue to hold once a chained song plays: the one it was chosen
/// from, unless the queue was replaced since, which then stays. The flag
/// says the replaced queue was kept.
fn promoted_queue(
    chained: Vec<Item>,
    chained_gen: u64,
    current: &[Item],
    now_gen: u64,
) -> (Vec<Item>, bool) {
    if chained_gen == now_gen {
        (chained, false)
    } else {
        (current.to_vec(), true)
    }
}

/// Why a prepared song may not be chained after all, checked under the
/// state lock: the player it follows changed, the queue it came from was
/// replaced, or another song got there first.
fn stale_reason(player_same: bool, queue_same: bool, occupied: bool) -> Option<&'static str> {
    if !player_same {
        Some("replaced while preparing")
    } else if !queue_same {
        Some("queue_changed while preparing")
    } else if occupied {
        Some("another already chained")
    } else {
        None
    }
}

/// `onPrepared` for the chained player: link it to the current one.
/// Returns false when `mp` is not the chained player.
pub(crate) fn on_prepared(env: &mut Env, mp: &JObject) -> R<bool> {
    let guard = state_lock()?;
    let mut next = next_lock()?;
    let Some(c) = next.as_mut() else {
        return Ok(false);
    };
    if !same(env, &c.player, mp)? {
        return Ok(false);
    }
    let current = guard.as_ref().and_then(|s| s.player.clone());
    let follows = match current {
        Some(p) => same(env, &p, c.after.as_obj())?,
        None => false,
    };
    if !follows {
        let c = next.take();
        drop(next);
        drop(guard);
        if let Some(c) = c {
            release(env, &c.player);
            log(&format!(
                "gapless dropped id={} reason=replaced while preparing",
                c.item.id
            ));
        }
        return Ok(true);
    }
    let linked = env
        .call_method(
            c.after.as_obj(),
            jni::jni_str!("setNextMediaPlayer"),
            jni::jni_sig!("(Landroid/media/MediaPlayer;)V"),
            &[JValue::Object(mp)],
        )
        .map_err(jerr("setNextMediaPlayer"));
    match linked {
        Ok(_) => {
            c.linked = true;
            log(&format!("gapless linked id={}", c.item.id));
        }
        Err(e) => {
            let why = take_exception(env);
            let c = next.take();
            drop(next);
            drop(guard);
            if let Some(c) = c {
                release(env, &c.player);
                log(&format!(
                    "gapless dropped id={} reason=link_failed: {e}{why}",
                    c.item.id
                ));
            }
        }
    }
    Ok(true)
}

/// `onError` for the chained player: unlink and let it go. Returns false
/// when `mp` is not the chained player.
pub(crate) fn on_error(env: &mut Env, mp: &JObject, what: i32, extra: i32) -> R<bool> {
    let ours = match next_lock()?.as_ref() {
        Some(c) => same(env, &c.player, mp)?,
        None => false,
    };
    if ours {
        unlink_next(env, &format!("error what={what} extra={extra}"))?;
    }
    Ok(ours)
}

/// For a song kept through a queue change in an unknown state: true when
/// it plays now (or was started here), false when it should be let go.
fn settle_unsure(env: &mut Env, c: &Chained) -> R<bool> {
    let playing = JniChain {
        env: &mut *env,
        chained: c,
    }
    .is_playing();
    match at_end(playing) {
        AtEnd::Promote => Ok(true),
        AtEnd::Drop => Ok(false),
        AtEnd::Start => {
            let started = env.call_method(
                c.player.as_obj(),
                jni::jni_str!("start"),
                jni::jni_sig!("()V"),
                &[],
            );
            let thrown = take_exception(env);
            let ok = started.is_ok() && thrown.is_empty();
            log(&format!(
                "gapless start id={} reason=playing_unknown ok={ok}",
                c.item.id
            ));
            Ok(ok)
        }
    }
}

/// What `onCompletion` hands on after a gapless start.
pub(crate) struct Promoted {
    pub(crate) old: GlobalRef,
    pub(crate) from: Item,
    pub(crate) item: Item,
    pub(crate) queue: Vec<Item>,
    pub(crate) player: GlobalRef,
    pub(crate) session: GlobalRef,
}

/// `onCompletion` for the current player `mp`: when the song after it was
/// linked, Android has started it, so it becomes the current player.
/// `None` when nothing was linked to `mp`; any chained player that did not
/// follow `mp` is let go then.
pub(crate) fn promote(env: &mut Env, mp: &JObject) -> R<Option<Promoted>> {
    let mut guard = state_lock()?;
    let Some(st) = guard.as_mut() else {
        return Ok(None);
    };
    let mut next = next_lock()?;
    let follows = match next.as_ref() {
        Some(c) => c.linked && same(env, &c.after, mp)?,
        None => return Ok(None),
    };
    let Some(c) = next.take() else {
        return Ok(None);
    };
    drop(next);
    if !follows {
        drop(guard);
        release(env, &c.player);
        log(&format!(
            "gapless dropped id={} reason=not_linked_at_end",
            c.item.id
        ));
        return Ok(None);
    }
    if c.unsure && !settle_unsure(env, &c)? {
        drop(guard);
        release(env, &c.player);
        log(&format!(
            "gapless dropped id={} reason=not_started_after_queue_change",
            c.item.id
        ));
        return Ok(None);
    }
    let Some(old) = st.player.replace(c.player.clone()) else {
        return Ok(None);
    };
    let from = st
        .current
        .replace(c.item.clone())
        .ok_or("player without an item")?;
    st.prepared = true;
    st.started = true;
    st.from_start = false;
    let (queue, kept) = promoted_queue(
        c.queue,
        c.queue_gen,
        &st.queue,
        QUEUE_GEN.load(Ordering::SeqCst),
    );
    if kept {
        // Android started it before the new queue could unlink it: it
        // plays, but the queue the listener set stays.
        log(&format!(
            "gapless promoted id={} queue=kept reason=queue_changed after linking",
            c.item.id
        ));
    }
    st.queue.clone_from(&queue);
    Ok(Some(Promoted {
        old,
        from,
        item: c.item,
        queue,
        player: c.player,
        session: st.session.clone(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, book: &str) -> Item {
        Item {
            id: id.to_owned(),
            title: String::new(),
            subtitle: String::new(),
            browsable: false,
            playable: true,
            art: String::new(),
            duration_ms: 0,
            album: String::new(),
            book: book.to_owned(),
            position_ms: 0,
            group: String::new(),
        }
    }

    #[test]
    fn the_next_row_of_the_queue_is_chained() {
        let q = [row("track/1", ""), row("track/2", ""), row("track/3", "")];
        assert_eq!(after(&q[0], &q), Ok(After::Queued(1)));
        assert_eq!(after(&q[1], &q), Ok(After::Queued(2)));
    }

    #[test]
    fn the_last_song_chains_nothing() {
        let q = [row("track/1", ""), row("track/2", "")];
        assert_eq!(after(&q[1], &q), Err(Refusal::EndOfQueue));
    }

    #[test]
    fn a_song_played_alone_asks_the_library() {
        let q = [row("track/1", "")];
        assert_eq!(after(&q[0], &q), Ok(After::Library));
        assert_eq!(after(&q[0], &[]), Ok(After::Library));
    }

    #[test]
    fn a_book_part_is_never_chained_either_side() {
        let parts = [row("track/1", "album/b"), row("track/2", "album/b")];
        assert_eq!(after(&parts[0], &parts), Err(Refusal::Book));
        let into = [row("track/1", ""), row("track/2", "album/b")];
        assert_eq!(after(&into[0], &into), Err(Refusal::Book));
    }

    #[test]
    fn a_song_missing_from_its_queue_follows_skip_from_the_first_row() {
        let q = [row("track/1", ""), row("track/2", "")];
        assert_eq!(after(&row("track/9", ""), &q), Ok(After::Queued(1)));
    }

    #[test]
    fn refusal_labels_are_distinct() {
        let all = [
            Refusal::Book,
            Refusal::EndOfQueue,
            Refusal::TestEntry,
            Refusal::SavedPosition,
            Refusal::Offline,
        ];
        let labels: std::collections::BTreeSet<_> = all.iter().map(|r| r.label()).collect();
        assert_eq!(labels.len(), all.len());
    }

    #[test]
    fn a_song_from_a_replaced_queue_is_not_chained() {
        assert_eq!(stale_reason(true, true, false), None);
        assert_eq!(
            stale_reason(true, false, false),
            Some("queue_changed while preparing")
        );
        assert_eq!(
            stale_reason(false, true, false),
            Some("replaced while preparing")
        );
        assert_eq!(
            stale_reason(true, true, true),
            Some("another already chained")
        );
    }

    #[test]
    fn a_song_started_after_the_queue_changed_keeps_the_new_queue() {
        let old = vec![row("a", ""), row("b", "")];
        let new = vec![row("a", ""), row("c", "")];
        let (queue, kept) = promoted_queue(old.clone(), 1, &new, 2);
        assert!(kept);
        assert_eq!(
            ids(&queue),
            ["a", "c"],
            "the replaced queue is not restored"
        );
        let (queue, kept) = promoted_queue(old, 2, &new, 2);
        assert!(!kept);
        assert_eq!(ids(&queue), ["a", "b"]);
    }

    #[test]
    fn a_chained_song_already_playing_survives_a_queue_change() {
        assert!(
            keep_on_queue_change(true, true),
            "cutting it off would stop the music"
        );
        assert!(!keep_on_queue_change(true, false));
        assert!(!keep_on_queue_change(false, false));
    }

    /// A fake whose song Android starts natively at a chosen call, unless
    /// it was unlinked by then.
    struct FakeChain {
        linked: bool,
        unlinked: bool,
        playing: bool,
        /// Android's completion lands just before this many calls have run.
        starts_at_call: usize,
        calls: usize,
        unlink_fails: bool,
        playing_fails: bool,
    }

    impl FakeChain {
        fn tick(&mut self) {
            self.calls += 1;
            if self.calls == self.starts_at_call && self.linked && !self.unlinked {
                self.playing = true;
            }
        }
    }

    impl Chain for FakeChain {
        fn linked(&self) -> bool {
            self.linked
        }
        fn unlink(&mut self) -> Result<(), ()> {
            self.tick();
            if self.unlink_fails {
                // The link state is unknown: Android may still start it.
                return Err(());
            }
            self.unlinked = true;
            Ok(())
        }
        fn is_playing(&mut self) -> Result<bool, ()> {
            self.tick();
            if self.playing_fails {
                return Err(());
            }
            Ok(self.playing)
        }
    }

    fn fake(starts_at_call: usize) -> FakeChain {
        FakeChain {
            linked: true,
            unlinked: false,
            playing: false,
            starts_at_call,
            calls: 0,
            unlink_fails: false,
            playing_fails: false,
        }
    }

    #[test]
    fn a_queue_change_never_releases_a_song_android_started() {
        // Started before the cut: it stays.
        let mut chain = fake(1);
        assert_eq!(
            cancel_chain(&mut chain),
            Cancel::Started,
            "started at the first call, it stays"
        );
        // A start that would land after the cut cannot happen, so a song
        // reported not playing is never playing when it is released.
        for at in 2..5 {
            let mut chain = fake(at);
            assert_eq!(cancel_chain(&mut chain), Cancel::Release);
            assert!(
                !chain.playing,
                "no native start after the unlink (call {at})"
            );
        }
        let mut unlinked = fake(1);
        unlinked.linked = false;
        assert_eq!(cancel_chain(&mut unlinked), Cancel::Release);
    }

    #[test]
    fn a_failed_unlink_or_play_check_keeps_the_chained_song() {
        // The cut failed: Android may still start the song, so releasing
        // it could stop the music. It stays, and is not asked about.
        let mut chain = fake(usize::MAX);
        chain.unlink_fails = true;
        assert_eq!(cancel_chain(&mut chain), Cancel::Unsure("unlink_failed"));
        assert_eq!(chain.calls, 1, "no play check after a failed cut");

        // The play check failed: it may already play, so it stays.
        let mut chain = fake(usize::MAX);
        chain.playing_fails = true;
        assert_eq!(cancel_chain(&mut chain), Cancel::Unsure("playing_unknown"));

        // Both fail: the first unknown wins.
        let mut chain = fake(usize::MAX);
        chain.unlink_fails = true;
        chain.playing_fails = true;
        assert_eq!(cancel_chain(&mut chain), Cancel::Unsure("unlink_failed"));
    }

    #[test]
    fn an_unsure_song_is_promoted_only_if_it_plays_at_the_end() {
        // The cut held, then the play check failed: the song is kept, but
        // Android can no longer start it.
        let mut chain = fake(3);
        chain.playing_fails = true;
        assert_eq!(cancel_chain(&mut chain), Cancel::Unsure("playing_unknown"));
        // The song before it completes. It never started, so it is let go
        // rather than promoted as playing.
        chain.playing_fails = false;
        assert_eq!(at_end(chain.is_playing()), AtEnd::Drop);
        assert!(!chain.playing, "no native start after the cut");

        // It plays at the end: Android started it, so it is promoted.
        assert_eq!(at_end(Ok(true)), AtEnd::Promote);
        // Still unknown: started by hand, never reported as playing idle.
        assert_eq!(at_end(Err(())), AtEnd::Start);
    }
}
