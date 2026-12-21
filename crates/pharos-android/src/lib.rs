//! The Rust side of the Pharos Android app: everything behind the generated
//! `PharosMediaService`, `PharosSessionCallback`, `PharosPlayerListener` and
//! `PharosSearchActivity` classes (see `pharos-classgen`). No Java or Kotlin
//! source exists; each Java entry point lands in one of these functions.
//!
//! The browse tree is the user's Pharos library (`content::Library`), plus a
//! Test folder of tones when built for the host check (see `fixture`). Library
//! calls block on the
//! network, so they run on worker threads attached to the JVM, and browse
//! results are detached and sent from there. Every call logs its inputs so a
//! logcat line proves each hop reached Rust; logs carry ids, never titles.

mod app;
mod art;
mod browse;
mod command;

mod compat;

mod debug;
mod fixture;
mod gapless;
mod link;

mod focus;

mod foreground;

mod network;

mod noisy;
mod player;

mod receiver;

mod resume;
mod runtime;
mod search;
mod service;
mod session;
pub mod snapshot;

mod voice;

pub use app::{
    ask_notification_permission, credentials_changed, credentials_kept, library, player,
    player_within, start_service, NotificationAsk,
};
use browse::*;
use command::*;
pub use link::{open_in_browser, take_link};
pub use pharos_content as content;
use player::*;
pub use resume::saved_ms as saved_resume_ms;
pub use runtime::{runtime, Player};
use search::*;
use service::*;
pub use service::{files_dir, set_init_hook, set_outside_used};
use session::*;

use std::path::Path;

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};

use jni::objects::{JObject, JString, JValue};

use jni::sys::{jlong, jobject};

use jni::{Env, EnvUnowned, JavaVM};

/// A reference to a Java object that outlives the call that made it.
#[derive(Clone)]
pub(crate) struct GlobalRef(std::sync::Arc<jni::refs::Global<JObject<'static>>>);

impl GlobalRef {
    /// Pins `obj` so it outlives the call; clones share one JNI reference.
    pub(crate) fn new(env: &mut Env, obj: &JObject) -> Result<Self, jni::errors::Error> {
        env.new_global_ref(obj)
            .map(|g| Self(std::sync::Arc::new(g)))
    }

    pub(crate) fn as_obj(&self) -> &JObject<'static> {
        &self.0
    }
}

const STATE_STOPPED: i32 = 1;

const STATE_PAUSED: i32 = 2;

const STATE_PLAYING: i32 = 3;

const STATE_ERROR: i32 = 7;

const STATE_BUFFERING: i32 = 6;

// PlaybackState.ACTION_*: STOP | PAUSE | PLAY | SKIP_TO_PREVIOUS |
// SKIP_TO_NEXT | SEEK_TO | PLAY_PAUSE | PLAY_FROM_MEDIA_ID | PLAY_FROM_SEARCH.
const ACTIONS: i64 = 1 | 2 | 4 | 16 | 32 | 256 | 512 | 1024 | 2048 | 16384 | 32768 | 65536;

const FLAG_BROWSABLE: i32 = 1;

const FLAG_PLAYABLE: i32 = 2;

const ROOT: &str = "root";

/// Browse lists kept so a played track can skip through its siblings.
const REMEMBERED_LISTS: usize = 32;

/// One row the car shows: a test entry, a library node, or a notice.
#[derive(Debug, Clone)]
struct Item {
    id: String,
    title: String,
    subtitle: String,
    browsable: bool,
    playable: bool,
    /// An http(s) image; empty for none.
    art: String,
    /// 0 when unknown.
    duration_ms: i64,
    /// Empty when unknown or not a track. "Part N of M" for a book's part.
    album: String,
    /// A book's title for one of its parts; empty for anything else.
    book: String,
    /// Where the server says a book's part stopped; 0 for none.
    position_ms: u64,
    /// The heading the car shows this row under; empty for none.
    group: String,
}

impl Item {
    fn of_node(n: content::Node) -> Self {
        Self {
            id: n.id,
            title: n.title,
            subtitle: n.subtitle,
            browsable: n.browsable,
            playable: n.playable,
            art: n.art_url.unwrap_or_default(),
            duration_ms: i64::try_from(n.duration_ms).unwrap_or(0),
            album: n.album,
            book: n.book,
            position_ms: n.position_ms,
            group: n.group,
        }
    }

    /// A row that is neither browsable nor playable: it only tells the
    /// driver something (a failure, the library being offline).
    fn notice(title: &str, why: &str) -> Self {
        Self {
            id: "notice".into(),
            title: title.to_owned(),
            subtitle: why.to_owned(),
            browsable: false,
            playable: false,
            art: String::new(),
            duration_ms: 0,
            album: String::new(),
            book: String::new(),
            position_ms: 0,
            group: String::new(),
        }
    }
}

struct State {
    service: GlobalRef,
    session: GlobalRef,
    player: Option<GlobalRef>,
    /// False while `player` is still preparing; transport calls wait for it.
    prepared: bool,
    /// `start` was called on the prepared player. Android rejects `pause` on
    /// one that is prepared but never started.
    started: bool,
    /// The play that made this player asked to start at 0, not at the saved
    /// position.
    from_start: bool,
    current: Option<Item>,
    /// What skip next/previous moves through; holds `current`.
    queue: Vec<Item>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
/// Signalled when `onCreate` sets [`STATE`], for commands that raced it.
static STATE_SET: Condvar = Condvar::new();

static VM: OnceLock<JavaVM> = OnceLock::new();

static LIBRARY: OnceLock<content::Library> = OnceLock::new();

/// App classes, looked up on the main thread: a thread attached from Rust
/// finds classes through the system loader, which does not see the app's.
struct Classes {
    listener: jni::refs::Global<jni::objects::JClass<'static>>,
    compat_item: jni::refs::Global<jni::objects::JClass<'static>>,
}

static CLASSES: OnceLock<Classes> = OnceLock::new();

/// Bumped by every play request; a library play that finishes resolving
/// after a newer request is dropped instead of replacing it.
static PLAY_GEN: AtomicU64 = AtomicU64::new(0);

/// Recent browse and search lists' playable rows, newest last.
static LISTS: Mutex<Vec<Vec<Item>>> = Mutex::new(Vec::new());

fn log(msg: &str) {
    #[cfg(target_os = "android")]
    {
        #[link(name = "log")]
        extern "C" {
            fn __android_log_write(
                prio: i32,
                tag: *const std::ffi::c_char,
                text: *const std::ffi::c_char,
            ) -> i32;
        }
        let Ok(text) = std::ffi::CString::new(msg.replace('\0', " ")) else {
            return;
        };
        // 4 = ANDROID_LOG_INFO.
        // SAFETY: both strings are NUL-terminated and live across the call.
        unsafe {
            __android_log_write(4, c"pharos-auto".as_ptr(), text.as_ptr());
        }
    }
    #[cfg(not(target_os = "android"))]
    eprintln!("pharos-auto: {msg}");
}

type R<T> = Result<T, String>;

fn jerr(what: &str) -> impl Fn(jni::errors::Error) -> String + '_ {
    move |e| format!("{what}: {e}")
}

/// Runs `f`; on error logs it with `context` and clears any Java exception,
/// naming its class, so the call returns to Java cleanly.
fn guarded<'l, T>(
    env: &mut Env<'l>,
    context: &str,
    fallback: T,
    f: impl FnOnce(&mut Env<'l>) -> R<T>,
) -> T {
    match f(env) {
        Ok(v) => v,
        Err(e) => {
            let exception = take_exception(env);
            log(&format!("{context} failed: {e}{exception}"));
            fallback
        }
    }
}

/// [`guarded`] for a Java entry point: also catches a panic, which must not
/// unwind into the JVM, and returns `fallback` for it.
fn guarded_native<'l, T: Copy>(
    env: &mut EnvUnowned<'l>,
    context: &str,
    fallback: T,
    f: impl FnOnce(&mut Env<'l>) -> R<T>,
) -> T {
    let outcome = env
        .with_env(|env| -> Result<T, jni::errors::Error> { Ok(guarded(env, context, fallback, f)) })
        .into_outcome();
    match outcome {
        jni::Outcome::Ok(v) => v,
        jni::Outcome::Err(e) => {
            log(&format!("{context} failed: {e}"));
            fallback
        }
        jni::Outcome::Panic(_) => {
            log(&format!("{context} failed: panic"));
            fallback
        }
    }
}

/// Clears a pending Java exception and names its class for the log.
/// The message stays out: it can name the server or a TLS reason.
pub(crate) fn take_exception(env: &mut Env) -> String {
    let Some(throwable) = env.exception_occurred() else {
        return String::new();
    };
    env.exception_clear();
    let name = env
        .call_method(
            &throwable,
            jni::jni_str!("getClass"),
            jni::jni_sig!("()Ljava/lang/Class;"),
            &[],
        )
        .and_then(|v| v.l())
        .and_then(|c| {
            env.call_method(
                &c,
                jni::jni_str!("getName"),
                jni::jni_sig!("()Ljava/lang/String;"),
                &[],
            )
        })
        .and_then(|v| v.l())
        .map_err(|e| e.to_string())
        .and_then(|s| string(env, &s));
    match name {
        Ok(n) => format!(" exception={n}"),
        Err(_) => " exception=unknown".to_owned(),
    }
}

fn string<'a>(env: &mut Env, s: &impl AsRef<JObject<'a>>) -> R<String> {
    let obj = s.as_ref();
    if obj.is_null() {
        return Ok(String::new());
    }
    let js = env.as_cast::<JString>(obj).map_err(jerr("get_string"))?;
    js.try_to_string(env).map_err(jerr("get_string"))
}

fn state_lock() -> R<MutexGuard<'static, Option<State>>> {
    STATE.lock().map_err(|_| "state mutex poisoned".to_owned())
}

/// Waits up to `limit` for `slot` to hold a value, returning how long that
/// took, or `None` if it was still empty at the limit.
fn wait_until_set<T>(
    slot: &Mutex<Option<T>>,
    set: &Condvar,
    limit: std::time::Duration,
) -> R<Option<std::time::Duration>> {
    let started = std::time::Instant::now();
    let guard = slot.lock().map_err(|_| "state mutex poisoned".to_owned())?;
    let (guard, _) = set
        .wait_timeout_while(guard, limit, |s| s.is_none())
        .map_err(|_| "state mutex poisoned".to_owned())?;
    Ok(guard.is_some().then(|| started.elapsed()))
}

impl ::log::Log for ContentLog {
    fn enabled(&self, m: &::log::Metadata) -> bool {
        m.level() <= ::log::Level::Info
    }
    fn log(&self, r: &::log::Record) {
        if self.enabled(r.metadata()) {
            log(&format!("content {}: {}", r.level(), r.args()));
        }
    }
    fn flush(&self) {}
}

/// Every `Java_` export, as addresses. The app's cdylib calls [`link`] so
/// the linker keeps these: an rlib's `#[no_mangle]` functions that nothing
/// in the final library reaches are dropped, and the JVM only finds out on
/// the first call. `jvm-check/run.sh` lists the .so's symbols to prove it.
pub fn exports() -> [*const (); 34] {
    [
        art::Java_com_alisonjenkins_pharos_auto_PharosArtProvider_delete as *const (),
        art::Java_com_alisonjenkins_pharos_auto_PharosArtProvider_getType as *const (),
        art::Java_com_alisonjenkins_pharos_auto_PharosArtProvider_insert as *const (),
        art::Java_com_alisonjenkins_pharos_auto_PharosArtProvider_onCreate as *const (),
        art::Java_com_alisonjenkins_pharos_auto_PharosArtProvider_openFile as *const (),
        art::Java_com_alisonjenkins_pharos_auto_PharosArtProvider_query as *const (),
        art::Java_com_alisonjenkins_pharos_auto_PharosArtProvider_update as *const (),
        compat::Java_com_alisonjenkins_pharos_auto_PharosCompatHandler_handleMessage as *const (),
        debug::Java_com_alisonjenkins_pharos_auto_PharosDebugReceiver_onReceive as *const (),
        focus::Java_com_alisonjenkins_pharos_auto_PharosPlayerListener_onAudioFocusChange
            as *const (),
        link::Java_com_alisonjenkins_pharos_auto_PharosLinkActivity_nativeOnCreate as *const (),
        network::Java_com_alisonjenkins_pharos_auto_PharosNetworkCallback_onAvailable as *const (),
        network::Java_com_alisonjenkins_pharos_auto_PharosNetworkCallback_onLost as *const (),
        noisy::Java_com_alisonjenkins_pharos_auto_PharosNoisyReceiver_onReceive as *const (),
        player::Java_com_alisonjenkins_pharos_auto_PharosPlayerListener_onCompletion as *const (),
        player::Java_com_alisonjenkins_pharos_auto_PharosPlayerListener_onError as *const (),
        player::Java_com_alisonjenkins_pharos_auto_PharosPlayerListener_onPrepared as *const (),
        search::Java_com_alisonjenkins_pharos_auto_PharosMediaService_onSearch as *const (),
        search::Java_com_alisonjenkins_pharos_auto_PharosSearchActivity_nativeOnCreate as *const (),
        search::Java_com_alisonjenkins_pharos_auto_PharosSessionCallback_onPlayFromSearch
            as *const (),
        search::Java_com_alisonjenkins_pharos_auto_PharosSessionCallback_onPrepareFromSearch
            as *const (),
        service::Java_com_alisonjenkins_pharos_auto_PharosMediaService_nativeOnCreate as *const (),
        service::Java_com_alisonjenkins_pharos_auto_PharosMediaService_nativeOnDestroy as *const (),
        service::Java_com_alisonjenkins_pharos_auto_PharosMediaService_onGetRoot as *const (),
        service::Java_com_alisonjenkins_pharos_auto_PharosMediaService_onLoadChildren as *const (),
        session::Java_com_alisonjenkins_pharos_auto_PharosSessionCallback_onPause as *const (),
        session::Java_com_alisonjenkins_pharos_auto_PharosSessionCallback_onPlay as *const (),
        session::Java_com_alisonjenkins_pharos_auto_PharosSessionCallback_onPlayFromMediaId
            as *const (),
        session::Java_com_alisonjenkins_pharos_auto_PharosSessionCallback_onPrepare as *const (),
        session::Java_com_alisonjenkins_pharos_auto_PharosSessionCallback_onPrepareFromMediaId
            as *const (),
        session::Java_com_alisonjenkins_pharos_auto_PharosSessionCallback_onSeekTo as *const (),
        session::Java_com_alisonjenkins_pharos_auto_PharosSessionCallback_onSkipToNext as *const (),
        session::Java_com_alisonjenkins_pharos_auto_PharosSessionCallback_onSkipToPrevious
            as *const (),
        session::Java_com_alisonjenkins_pharos_auto_PharosSessionCallback_onStop as *const (),
    ]
}

/// Keeps every JNI export in the final library. Call it once from the
/// app's cdylib, for example from a `#[used]` static or its own export.
pub fn link() {
    std::hint::black_box(exports());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_returns_once_the_slot_is_set() -> R<()> {
        static SLOT: Mutex<Option<u32>> = Mutex::new(None);
        static SET: Condvar = Condvar::new();
        let setter = std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            if let Ok(mut s) = SLOT.lock() {
                *s = Some(1);
            }
            SET.notify_all();
        });
        let waited = wait_until_set(&SLOT, &SET, std::time::Duration::from_secs(5))?;
        setter.join().map_err(|_| "setter panicked".to_owned())?;
        let waited = waited.ok_or("still empty")?;
        assert!(waited < std::time::Duration::from_secs(5), "{waited:?}");
        Ok(())
    }

    #[test]
    fn a_wait_on_an_empty_slot_gives_up_at_the_limit() -> R<()> {
        let slot: Mutex<Option<u32>> = Mutex::new(None);
        let set = Condvar::new();
        let limit = std::time::Duration::from_millis(30);
        assert_eq!(wait_until_set(&slot, &set, limit)?, None);
        Ok(())
    }

    #[test]
    fn a_wait_on_a_set_slot_returns_at_once() -> R<()> {
        let slot = Mutex::new(Some(1));
        let set = Condvar::new();
        let waited = wait_until_set(&slot, &set, std::time::Duration::from_secs(5))?;
        assert!(waited.is_some_and(|w| w < std::time::Duration::from_secs(1)));
        Ok(())
    }

    #[test]
    fn prefetch_is_refused_until_the_video_accounting_is_installed() {
        assert_eq!(
            service::prefetch_refusal(false),
            Some("video accounting is not installed")
        );
        assert_eq!(service::prefetch_refusal(true), None);
        // Nothing in this process installed it.
        assert!(!service::accounting_installed());
    }

    #[test]
    fn link_lists_every_export_once() {
        let mut seen = exports().to_vec();
        seen.sort();
        seen.dedup();
        assert_eq!(seen.len(), exports().len());
        assert!(seen.iter().all(|p| !p.is_null()));
        link();
    }

    #[test]
    fn track_length_prefers_the_player_and_falls_back_to_the_server() {
        assert_eq!(track_length(57_887, 57_840), (57_887, "player"));
        assert_eq!(track_length(-1, 316_160), (316_160, "server"));
        assert_eq!(track_length(0, 0), (0, "server"));
    }

    #[test]
    fn a_node_runtime_becomes_the_item_duration() {
        let track = |ms| content::Node {
            id: "track/1".into(),
            title: "A Song".into(),
            subtitle: String::new(),
            browsable: false,
            playable: true,
            art_url: None,
            stream_url: None,
            duration_ms: ms,
            album: "An Album".into(),
            book: String::new(),
            position_ms: 0,
            group: String::new(),
        };
        let item = Item::of_node(track(22_253));
        assert_eq!(
            (item.duration_ms, item.album.as_str()),
            (22_253, "An Album")
        );
        assert_eq!(Item::of_node(track(u64::MAX)).duration_ms, 0);
    }
}
