//! `PharosSessionCallback`: transport, skip, seek and prepare, and the
//! session state and metadata the car reads.

use super::*;

macro_rules! callback {
    ($fn:ident, $name:literal, |$env:ident| $body:expr) => {
        #[no_mangle]
        pub extern "system" fn $fn<'l>(mut env: EnvUnowned<'l>, _this: JObject<'l>) {
            log(concat!("session ", $name));
            guarded_native(&mut env, $name, (), |$env| $body)
        }
    };
}

pub(crate) fn set_playback_state(
    env: &mut Env,
    session: &JObject,
    state: i32,
    position_ms: i64,
) -> R<()> {
    publish_state(env, session, state, position_ms, None)
}

/// ERROR with `message`, which the car shows (and reads out) to the driver.
pub(crate) fn set_error(env: &mut Env, session: &JObject, message: &str) -> R<()> {
    publish_state(env, session, STATE_ERROR, 0, Some(message))
}

pub(crate) fn publish_state(
    env: &mut Env,
    session: &JObject,
    state: i32,
    position_ms: i64,
    error: Option<&str>,
) -> R<()> {
    snapshot::note_state(state, position_ms, error);
    let b = env
        .new_object(
            jni::jni_str!("android/media/session/PlaybackState$Builder"),
            jni::jni_sig!("()V"),
            &[],
        )
        .map_err(jerr("PlaybackState.Builder"))?;
    let speed = if state == STATE_PLAYING { 1.0f32 } else { 0.0 };
    env.call_method(
        &b,
        jni::jni_str!("setState"),
        jni::jni_sig!("(IJF)Landroid/media/session/PlaybackState$Builder;"),
        &[
            JValue::Int(state),
            JValue::Long(position_ms),
            JValue::Float(speed),
        ],
    )
    .map_err(jerr("setState"))?;
    env.call_method(
        &b,
        jni::jni_str!("setActions"),
        jni::jni_sig!("(J)Landroid/media/session/PlaybackState$Builder;"),
        &[JValue::Long(ACTIONS)],
    )
    .map_err(jerr("setActions"))?;
    if let Some(message) = error {
        let m = JObject::from(env.new_string(message).map_err(jerr("error message"))?);
        env.call_method(
            &b,
            jni::jni_str!("setErrorMessage"),
            jni::jni_sig!(
                "(Ljava/lang/CharSequence;)Landroid/media/session/PlaybackState$Builder;"
            ),
            &[JValue::Object(&m)],
        )
        .map_err(jerr("setErrorMessage"))?;
    }
    let ps = env
        .call_method(
            &b,
            jni::jni_str!("build"),
            jni::jni_sig!("()Landroid/media/session/PlaybackState;"),
            &[],
        )
        .and_then(|v| v.l())
        .map_err(jerr("PlaybackState.build"))?;
    env.call_method(
        session,
        jni::jni_str!("setPlaybackState"),
        jni::jni_sig!("(Landroid/media/session/PlaybackState;)V"),
        &[JValue::Object(&ps)],
    )
    .map_err(jerr("setPlaybackState"))?;
    foreground::sync(env, state);
    Ok(())
}

/// Title, artist and album for the car's now-playing screen. A book's part
/// shows the book, then "Part N of M · author", rather than the file's own
/// chapter title.
fn now_playing(e: &Item) -> (&str, String, &str) {
    if e.book.is_empty() {
        (&e.title, e.subtitle.clone(), &e.album)
    } else {
        // The car shows only the title and artist lines, so the part goes on
        // the artist line.
        let artist = [e.album.as_str(), e.subtitle.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
        (&e.book, artist, &e.album)
    }
}

pub(crate) fn set_metadata(env: &mut Env, session: &JObject, e: &Item, duration_ms: i64) -> R<()> {
    let (title, artist, album) = now_playing(e);
    foreground::describe(title, &artist)?;
    let b = env
        .new_object(
            jni::jni_str!("android/media/MediaMetadata$Builder"),
            jni::jni_sig!("()V"),
            &[],
        )
        .map_err(jerr("MediaMetadata.Builder"))?;
    let mut fields = vec![
        ("android.media.metadata.MEDIA_ID", e.id.clone()),
        ("android.media.metadata.TITLE", title.to_owned()),
        ("android.media.metadata.ARTIST", artist),
    ];
    if !album.is_empty() {
        fields.push(("android.media.metadata.ALBUM", album.to_owned()));
    }
    if !e.art.is_empty() {
        let uri = art::art_uri(&e.art);
        fields.push(("android.media.metadata.ALBUM_ART_URI", uri.clone()));
        fields.push(("android.media.metadata.DISPLAY_ICON_URI", uri));
    }
    for (key, value) in fields {
        let k = JObject::from(env.new_string(key).map_err(jerr("key"))?);
        let v = JObject::from(env.new_string(value).map_err(jerr("value"))?);
        env.call_method(
            &b,
            jni::jni_str!("putString"),
            jni::jni_sig!(
                "(Ljava/lang/String;Ljava/lang/String;)Landroid/media/MediaMetadata$Builder;"
            ),
            &[JValue::Object(&k), JValue::Object(&v)],
        )
        .map_err(jerr("putString"))?;
    }
    let k = JObject::from(
        env.new_string("android.media.metadata.DURATION")
            .map_err(jerr("key"))?,
    );
    env.call_method(
        &b,
        jni::jni_str!("putLong"),
        jni::jni_sig!("(Ljava/lang/String;J)Landroid/media/MediaMetadata$Builder;"),
        &[JValue::Object(&k), JValue::Long(duration_ms)],
    )
    .map_err(jerr("putLong"))?;
    let md = env
        .call_method(
            &b,
            jni::jni_str!("build"),
            jni::jni_sig!("()Landroid/media/MediaMetadata;"),
            &[],
        )
        .and_then(|v| v.l())
        .map_err(jerr("MediaMetadata.build"))?;
    env.call_method(
        session,
        jni::jni_str!("setMetadata"),
        jni::jni_sig!("(Landroid/media/MediaMetadata;)V"),
        &[JValue::Object(&md)],
    )
    .map_err(jerr("setMetadata"))?;
    Ok(())
}

/// The ids of `items`, in order.
pub(crate) fn ids(items: &[Item]) -> Vec<String> {
    items.iter().map(|i| i.id.clone()).collect()
}

/// Calls `method` on the current player, then publishes `state`.
pub(crate) fn transport(env: &mut Env, method: &str, state: i32) -> R<()> {
    transport_with(env, method, state, true)
}

/// [`transport`]; `explicit` is false for a pause the system caused (a
/// transient focus loss), which must not cancel the resume-on-gain it set.
pub(crate) fn transport_with(env: &mut Env, method: &str, state: i32, explicit: bool) -> R<()> {
    if method == "stop" {
        supersede();
    }
    if cancels_resume_on_gain(method, explicit) {
        focus::note_user_pause();
    } else if method == "start" && explicit {
        focus::note_user_play();
    }
    let mut guard = state_lock()?;
    let st = guard.as_mut().ok_or("transport before onCreate")?;
    let session = st.session.clone();
    let Some(player) = st.player.clone() else {
        log(&format!("{method}: nothing loaded, ignored"));
        return Ok(());
    };
    if method == "stop" {
        gapless::drop_next(env, "stop")?;
        let prepared = st.prepared;
        st.player = None;
        st.prepared = false;
        st.started = false;
        drop(guard);
        return stop_player(env, &session, &player, prepared);
    }
    if !st.prepared {
        if method == "pause" {
            cancel_start();
            drop(guard);
            log("pause: player still preparing, will not start when ready");
            return set_playback_state(env, session.as_obj(), state, 0);
        }
        log(&format!("{method}: player still preparing, ignored"));
        return Ok(());
    }
    let started = st.started;
    drop(guard);
    if method != "start" {
        return call_transport(env, method, state, started, &session, &player);
    }
    // Android 15 (targetSdk 35+) refuses audio focus to an app that is
    // neither on top nor in a foreground service, and a car or notification
    // press arrives as neither: go foreground first.
    foreground::sync(env, STATE_PLAYING);
    let played = match focus::request(env) {
        Ok(true) => call_transport(env, method, state, started, &session, &player).map(|()| true),
        Ok(false) => {
            log("start: audio focus refused, not started");
            Ok(false)
        }
        Err(e) => Err(e),
    };
    // Nothing is playing unless the start went through, so the service must
    // not stay in the foreground it took above, whether focus was refused or
    // the focus request or the player's start failed.
    if !matches!(played, Ok(true)) {
        release_failed_start(env, &player, "start");
    }
    played.map(|_| ())
}

/// Takes back the foreground a start promised `player` before it failed.
///
/// A Java exception the failure left pending is cleared and logged first:
/// no further JNI call is safe while one is pending, and the foreground
/// change below is several. The decision and the change are made under the
/// state lock, so a newer play cannot set its player in between and have
/// its foreground taken away: paused while `player` is still the current
/// one, stopped if a stop took it away and nothing replaced it, and left
/// alone when a newer play owns the foreground.
pub(crate) fn release_failed_start(env: &mut Env, player: &GlobalRef, what: &str) {
    let exception = crate::take_exception(env);
    if !exception.is_empty() {
        log(&format!("{what}: failed{exception}"));
    }
    let Ok(guard) = state_lock() else {
        foreground::sync(env, STATE_PAUSED);
        return;
    };
    let now = match guard.as_ref().and_then(|st| st.player.as_ref()) {
        None => Some(STATE_STOPPED),
        Some(now) => match env.is_same_object(now.as_obj(), player.as_obj()) {
            Ok(false) => None,
            Ok(true) | Err(_) => Some(STATE_PAUSED),
        },
    };
    if let Some(now) = now {
        foreground::sync(env, now);
    }
    drop(guard);
}

/// Calls `method` on a prepared `player` and publishes the new state.
fn call_transport(
    env: &mut Env,
    method: &str,
    state: i32,
    started: bool,
    session: &GlobalRef,
    player: &GlobalRef,
) -> R<()> {
    if player_call_valid(method, started) {
        env.call_method(
            player.as_obj(),
            jni::strings::JNIString::new(method),
            jni::jni_sig!("()V"),
            &[],
        )
        .map_err(jerr(method))?;
        if method == "start" {
            // Only if the player whose start just succeeded is still current:
            // a newer play may have replaced it while the lock was released.
            if let Some(st) = state_lock()?.as_mut() {
                let same = match st.player.as_ref() {
                    Some(now) => env
                        .is_same_object(now.as_obj(), player.as_obj())
                        .map_err(jerr("isSameObject"))?,
                    None => false,
                };
                if same {
                    st.started = true;
                }
            }
        }
    } else {
        log(&format!(
            "{method}: player was prepared but never started, no call needed"
        ));
    }
    let pos = env
        .call_method(
            player.as_obj(),
            jni::jni_str!("getCurrentPosition"),
            jni::jni_sig!("()I"),
            &[],
        )
        .and_then(|v| v.i())
        .map_err(jerr("getCurrentPosition"))?;
    if method != "start" {
        resume::note(i64::from(pos), method)?;
    }
    set_playback_state(env, session.as_obj(), state, i64::from(pos))
}

/// A user's pause or stop forgets a pending resume-on-gain; a start, or a
/// pause the system made, keeps it.
fn cancels_resume_on_gain(method: &str, explicit: bool) -> bool {
    method != "start" && explicit
}

/// Whether `method` may be called on a prepared player. Android rejects
/// `pause` before the first `start`; the item is already not playing.
fn player_call_valid(method: &str, started: bool) -> bool {
    method != "pause" || started
}

/// Stops and releases `player`, already taken out of the state, so a later
/// play creates a fresh one. Its position is saved first when it was
/// prepared.
fn stop_player(env: &mut Env, session: &GlobalRef, player: &GlobalRef, prepared: bool) -> R<()> {
    let saved = (|| -> R<i32> {
        if !prepared {
            return Ok(0);
        }
        env.call_method(
            player.as_obj(),
            jni::jni_str!("stop"),
            jni::jni_sig!("()V"),
            &[],
        )
        .map_err(jerr("stop"))?;
        let pos = env
            .call_method(
                player.as_obj(),
                jni::jni_str!("getCurrentPosition"),
                jni::jni_sig!("()I"),
                &[],
            )
            .and_then(|v| v.i())
            .map_err(jerr("getCurrentPosition"))?;
        resume::note_for(env, player, i64::from(pos), "stop")?;
        Ok(pos)
    })();
    if saved.is_err() {
        // A pending Java exception would fail the release below.
        let _ = take_exception(env);
    }
    resume::drop_for(env, player)?;
    let released = env
        .call_method(
            player.as_obj(),
            jni::jni_str!("release"),
            jni::jni_sig!("()V"),
            &[],
        )
        .map_err(jerr("release"));
    let pos = saved?;
    released?;
    // A play that arrived meanwhile owns focus and the playback state now.
    let replaced = state_lock()?.as_ref().is_some_and(|s| s.player.is_some());
    if replaced {
        log(&format!(
            "stop: released the player, prepared={prepared}; a newer player owns focus and state"
        ));
        return Ok(());
    }
    focus::abandon(env)?;
    log(&format!("stop: released the player, prepared={prepared}"));
    set_playback_state(env, session.as_obj(), STATE_STOPPED, i64::from(pos))
}

/// Moves `step` through the queue; past either end it wraps when `wrap`,
/// and stops otherwise. An empty queue plays the first test entry when the
/// test catalogue is built in, and does nothing otherwise.
pub(crate) fn skip(env: &mut Env, step: isize, wrap: bool) -> R<()> {
    let (current, queue) = {
        let guard = state_lock()?;
        let st = guard.as_ref().ok_or("skip before onCreate")?;
        (st.current.as_ref().map(|i| i.id.clone()), st.queue.clone())
    };
    if queue.is_empty() {
        let Some(first) = fixture::playables().into_iter().next() else {
            log("skip verdict=none reason=empty_queue");
            return Ok(());
        };
        return start(env, &first.id, None);
    }
    // A track played alone (from search, or offline) still has an album.
    if queue.len() == 1 && step == 1 {
        if let (Some(cur), Some(lib)) = (current.as_deref(), LIBRARY.get()) {
            if let Some(next) = lib.play_queue(cur).into_iter().next() {
                log("skip: next from the library's play queue");
                return start(env, &next, None);
            }
        }
    }
    let at = current
        .and_then(|c| queue.iter().position(|i| i.id == c))
        .unwrap_or(0);
    let len = queue.len() as isize;
    let next = at as isize + step;
    if !wrap && !(0..len).contains(&next) {
        log("skip: end of the queue, stopping");
        transport(env, "stop", STATE_STOPPED)?;
        snapshot::mark_ended();
        return Ok(());
    }
    let id = queue[next.rem_euclid(len) as usize].id.clone();
    start(env, &id, Some(queue))
}

/// Points the session at the app's launcher activity,
/// so a tap on the media notification or the car's app button opens the app.
pub(crate) fn set_session_activity(env: &mut Env, ctx: &JObject, session: &JObject) -> R<()> {
    const FLAG_IMMUTABLE: i32 = 67_108_864;
    let class = env
        .find_class(jni::jni_str!("dev/dioxus/main/MainActivity"))
        .map_err(jerr("find MainActivity"))?;
    let intent = env
        .new_object(
            jni::jni_str!("android/content/Intent"),
            jni::jni_sig!("(Landroid/content/Context;Ljava/lang/Class;)V"),
            &[JValue::Object(ctx), JValue::Object(&class)],
        )
        .map_err(jerr("Intent"))?;
    let pi = env
        .call_static_method(
            jni::jni_str!("android/app/PendingIntent"),
            jni::jni_str!("getActivity"),
            jni::jni_sig!(
                "(Landroid/content/Context;ILandroid/content/Intent;I)Landroid/app/PendingIntent;"
            ),
            &[
                JValue::Object(ctx),
                JValue::Int(0),
                JValue::Object(&intent),
                JValue::Int(FLAG_IMMUTABLE),
            ],
        )
        .and_then(|v| v.l())
        .map_err(jerr("PendingIntent.getActivity"))?;
    env.call_method(
        session,
        jni::jni_str!("setSessionActivity"),
        jni::jni_sig!("(Landroid/app/PendingIntent;)V"),
        &[JValue::Object(&pi)],
    )
    .map_err(jerr("setSessionActivity"))?;
    Ok(())
}

/// The keys of `extras`, for logs: which hints (focus, title, artist) the
/// assistant sent with a request.
pub(crate) fn bundle_keys(env: &mut Env, extras: &JObject) -> R<String> {
    if extras.is_null() {
        return Ok("null".into());
    }
    let keys = env
        .call_method(
            extras,
            jni::jni_str!("keySet"),
            jni::jni_sig!("()Ljava/util/Set;"),
            &[],
        )
        .and_then(|v| v.l())
        .map_err(jerr("keySet"))?;
    let text = env
        .call_method(
            &keys,
            jni::jni_str!("toString"),
            jni::jni_sig!("()Ljava/lang/String;"),
            &[],
        )
        .and_then(|v| v.l())
        .map_err(jerr("keySet.toString"))?;
    string(env, &text)
}

/// Loads `item` without starting it, as the PREPARE actions ask: its
/// metadata and PAUSED. A later onPlay plays it.
pub(crate) fn prepare(env: &mut Env, item: Item, queue: Vec<Item>) -> R<()> {
    prepare_at(env, item, queue, supersede())
}

/// [`prepare`] for a request that already holds its generation `gen`; a
/// newer request made meanwhile drops it.
pub(crate) fn prepare_at(env: &mut Env, item: Item, mut queue: Vec<Item>, gen: u64) -> R<()> {
    let session = {
        let mut guard = state_lock()?;
        if !is_current(gen) {
            log(&format!(
                "prepare id={}: a newer request superseded it, dropped",
                item.id
            ));
            return Ok(());
        }
        let st = guard.as_mut().ok_or("prepare before onCreate")?;
        gapless::drop_next(env, "track_change")?;
        if let Some(old) = st.player.take() {
            resume::leave(env, "track_change")?;
            let _ = env.call_method(
                old.as_obj(),
                jni::jni_str!("release"),
                jni::jni_sig!("()V"),
                &[],
            );
        }
        st.prepared = false;
        st.started = false;
        st.from_start = false;
        if !queue.iter().any(|i| i.id == item.id) {
            queue = vec![item.clone()];
        }
        snapshot::note_track(&item.id, &ids(&queue), item.duration_ms);
        st.current = Some(item.clone());
        st.queue = queue;
        st.session.clone()
    };
    set_metadata(env, session.as_obj(), &item, item.duration_ms)?;
    set_playback_state(env, session.as_obj(), STATE_PAUSED, 0)?;
    log(&format!("prepared id={}", item.id));
    Ok(())
}

/// Prepares `id`: a test entry at once, a library node from a worker.
pub(crate) fn prepare_id(env: &mut Env, id: &str) -> R<()> {
    let gen = supersede();
    if let Some(item) = fixture::playable(id) {
        return prepare_at(env, item, fixture::playables(), gen);
    }
    let id = id.to_owned();
    on_worker("prepare", move |env| {
        let lib = LIBRARY.get().ok_or("library not connected")?;
        let node = lib
            .node(&id)
            .map_err(|e| format!("node {id}: {}", e.redacted()))?;
        prepare_at(env, Item::of_node(node), queue_for(&id), gen)
    })
}

callback!(
    Java_com_alisonjenkins_pharos_auto_PharosSessionCallback_onPlay,
    "onPlay",
    |env| { apply(env, Command::Resume, Source::Car) }
);

callback!(
    Java_com_alisonjenkins_pharos_auto_PharosSessionCallback_onPause,
    "onPause",
    |env| { apply(env, Command::Pause, Source::Car) }
);

callback!(
    Java_com_alisonjenkins_pharos_auto_PharosSessionCallback_onStop,
    "onStop",
    |env| { apply(env, Command::Stop, Source::Car) }
);

callback!(
    Java_com_alisonjenkins_pharos_auto_PharosSessionCallback_onSkipToNext,
    "onSkipToNext",
    |env| { apply(env, Command::Next, Source::Car) }
);

callback!(
    Java_com_alisonjenkins_pharos_auto_PharosSessionCallback_onSkipToPrevious,
    "onSkipToPrevious",
    |env| { apply(env, Command::Previous, Source::Car) }
);

#[no_mangle]
pub extern "system" fn Java_com_alisonjenkins_pharos_auto_PharosSessionCallback_onSeekTo<'l>(
    mut env: EnvUnowned<'l>,
    _this: JObject<'l>,
    pos: jlong,
) {
    guarded_native(&mut env, "onSeekTo", (), |env| {
        log(&format!("session onSeekTo pos_ms={pos}"));
        apply(
            env,
            Command::Seek(u64::try_from(pos).unwrap_or(0)),
            Source::Car,
        )
    })
}

#[no_mangle]
pub extern "system" fn Java_com_alisonjenkins_pharos_auto_PharosSessionCallback_onPlayFromMediaId<
    'l,
>(
    mut env: EnvUnowned<'l>,
    _this: JObject<'l>,
    id: JString<'l>,
    _extras: JObject<'l>,
) {
    guarded_native(&mut env, "onPlayFromMediaId", (), |env| {
        let id = string(env, &id)?;
        log(&format!("session onPlayFromMediaId id={id}"));
        if is_book_id(&id) {
            return play_book(&id, supersede(), false);
        }
        apply(env, play_from(&id), Source::Car)
    })
}

callback!(
    Java_com_alisonjenkins_pharos_auto_PharosSessionCallback_onPrepare,
    "onPrepare",
    |env| {
        let current = state_lock()?.as_ref().and_then(|s| s.current.clone());
        match current {
            Some(item) => {
                let queue = state_lock()?
                    .as_ref()
                    .map(|s| s.queue.clone())
                    .unwrap_or_default();
                prepare(env, item, queue)
            }
            None => match fixture::playables().into_iter().next() {
                Some(first) => prepare(env, first, fixture::playables()),
                None => Ok(()),
            },
        }
    }
);

#[no_mangle]
pub extern "system" fn Java_com_alisonjenkins_pharos_auto_PharosSessionCallback_onPrepareFromMediaId<
    'l,
>(
    mut env: EnvUnowned<'l>,
    _this: JObject<'l>,
    id: JString<'l>,
    _extras: JObject<'l>,
) {
    guarded_native(&mut env, "onPrepareFromMediaId", (), |env| {
        let id = string(env, &id)?;
        log(&format!("session onPrepareFromMediaId id={id}"));
        prepare_id(env, &id)
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_an_explicit_pause_or_stop_cancels_resume_on_gain() {
        assert!(cancels_resume_on_gain("pause", true));
        assert!(cancels_resume_on_gain("stop", true));
        assert!(
            !cancels_resume_on_gain("pause", false),
            "focus loss keeps it"
        );
        assert!(!cancels_resume_on_gain("start", true));
    }

    #[test]
    fn pause_is_not_called_on_a_player_that_never_started() {
        assert!(!player_call_valid("pause", false));
        assert!(player_call_valid("pause", true));
        assert!(player_call_valid("start", false));
    }

    use super::*;
    use pharos_content as content;

    fn row(book: &str) -> Item {
        Item::of_node(content::Node {
            id: "track/1".into(),
            title: "Chapter One".into(),
            subtitle: "An Author".into(),
            browsable: false,
            playable: true,
            art_url: None,
            stream_url: None,
            duration_ms: 1,
            album: "Part 2 of 9".into(),
            book: book.into(),
            position_ms: 0,
            group: String::new(),
        })
    }

    #[test]
    fn a_books_part_shows_the_book_its_author_and_which_part() {
        assert_eq!(
            now_playing(&row("A Book")),
            (
                "A Book",
                "Part 2 of 9 · An Author".to_owned(),
                "Part 2 of 9"
            )
        );
        assert_eq!(
            now_playing(&row("")),
            ("Chapter One", "An Author".to_owned(), "Part 2 of 9"),
            "anything else keeps its own title"
        );
    }
}
