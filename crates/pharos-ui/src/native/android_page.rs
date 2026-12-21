//! The Android TV app's platform module (spec 025, ADR-0061): the same
//! calls as [`web`](super), for the shared `App` running natively in Rust
//! with the system WebView only drawing the DOM. It started as a copy of
//! `host.rs`, so a call the browser gains is a compile error here until it
//! has an Android twin; a stub still marked `android: not yet` answers as
//! the host does.
//!
//! How it reaches the page (spec 025, "How the Android UI reads the DOM"):
//! one long-lived script (`BRIDGE_JS`) sends keys, Back (`popstate`, which
//! an `on_back` guard may take before any route hears it) and the
//! viewport into Rust, which keeps them in thread-locals read
//! synchronously; reads made on a key press run as one batched
//! `document::eval`; calls with no answer are a spawned eval. The page's
//! requests to the server (posters, streams, subtitles, the UI's fonts and
//! stylesheet) are answered by `use_server_proxy`, which fetches them with
//! the device token in a header, so no token is ever in a URL. Pure rules
//! live in `tv_page`, which host tests cover.

// Mirrors the browser module's surface; some of it only the browser uses.
#![allow(dead_code)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use dioxus::core::{spawn_forever, try_consume_context};
use dioxus::prelude::document::{self, Document, Eval};

use super::android::{self, Closed, NetError};
use super::kept_video::{
    landed, loudness, request_class, request_key, request_line, url_path, Landed, Loudness,
    StoredFile, Verdict,
};
use super::kept_video_disk::{
    iso_now, Body, BoxFut, Budget, DiskVideoStore, Env, FetchError, Fetcher, OpenFailed,
};
use super::offline_video::{self, ResumeError, Resumed, Session};
use super::tv_page::{self, Bridge, Paths};
use super::tv_turn;
use pharos_api::pharos_capnp::bootstrap;

use pharos_client::api::{Capabilities, ClientEvent, NativeApi};
use pharos_client::CallInfo;

use super::hls_trace::{Flush, PlayTrace, Report, ENGINE_HLSJS};
use super::machine::{Probe, SignInReply, SignOutReply};
use super::playback::{
    Engine, FailureKind, Fatal, LibraryTransition, MediaState, OverlayEffect, PlaybackEngine,
    SubtitleSize,
};

const NO_BROWSER: &str = "the native app needs a browser";

pub struct Connection {
    closed: Closed,
}

pub struct Open {
    pub conn: Connection,
    /// The API and the token it was resumed with, one value.
    pub session: Session<NativeApi>,
    pub server_schema: Option<u32>,
}

pub enum OpenError {
    NotOpened(Probe),
    NotSignedIn,
    /// The server refused the token, which could be neither removed nor
    /// marked revoked: signed out here, but a restart may resume it.
    NotSignedInTokenKept,
    Resume(String),
}

/// The server this app talks to.
pub fn server() -> String {
    // Read once: nothing in the app writes the file, and artwork asks per image.
    static BASE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BASE.get_or_init(|| tv_page::server_base(android::load_server().as_deref()))
        .clone()
}

/// Artwork on the TV straight from the server, which serves it without the
/// token (keyed tags, ADR-0073). Through the proxy each image held one of the
/// WebView's request threads for seconds, and the bridge's own calls queued
/// behind them: a D-pad press took up to 45 s to answer. The phone's WebView
/// cannot resolve the server's name, so there artwork goes through the proxy.
pub fn art_src(src: &str) -> String {
    let shell = super::shell::current();
    if tv_page::is_server_art(src) {
        ART_ROUTE_LOGGED.call_once(|| {
            log::info!(
                "pharos: art route shell={} verdict={}",
                shell.label(),
                if shell == super::shell::Shell::AndroidPhone {
                    "proxy"
                } else {
                    "direct"
                }
            );
        });
    }
    tv_page::art_src_for(shell, &server(), src)
}

static ART_ROUTE_LOGGED: std::sync::Once = std::sync::Once::new();

/// Connect, then resume with the stored device token. No token, or one the
/// server refuses, is `NotSignedIn`: the sign-in form shows.
pub async fn open(call: &CallInfo) -> Result<Open, OpenError> {
    install_bridge();
    let base = server();
    let started = now_ms();
    let (client, system, closed) = android::connect(&base).await.map_err(|e| {
        log::warn!(
            "pharos: open failed server={base} error={e} connect_ms={:.0}",
            now_ms() - started
        );
        OpenError::NotOpened(Probe::Failed(e))
    })?;
    let connected = now_ms();
    spawn_forever(system);
    // None of the three needs another's answer, so they share one wait: the
    // capability probe is a WebView round trip and the other two are RPCs.
    let probe = async {
        if lock(&CAPS).is_some() {
            return None;
        }
        probe_capabilities().await;
        Some(now_ms() - connected)
    };
    let info = async {
        let schema = pharos_client::server_schema_version(&client, call)
            .await
            .inspect_err(|e| log::warn!("pharos: serverInfo failed: {e}"))
            .ok();
        (schema, now_ms() - connected)
    };
    let resumer = PhoneResumer {
        client: &client,
        closed: &closed,
        call,
    };
    let resume = async {
        let resumed = offline_video::resume_session(&resumer).await;
        let ms = (!matches!(resumed, Resumed::NoToken)).then(|| now_ms() - connected);
        (resumed, ms)
    };
    let (probe_ms, (server_schema, server_info_ms), (resumed, resume_ms)) =
        futures_util::join!(probe, info, resume);
    // A step that did not run says so instead of carrying a duration.
    let ms =
        |d: Option<f64>, skipped: &str| d.map_or_else(|| skipped.to_owned(), |d| format!("{d:.0}"));
    let timing = format!(
        "connect_ms={:.0} probe_ms={} server_info_ms={server_info_ms:.0} resume_ms={} total_ms={:.0}",
        connected - started,
        ms(probe_ms, "cached"),
        ms(resume_ms, "no_token"),
        now_ms() - started,
    );
    match resumed {
        Resumed::NoToken => {
            log::info!("pharos: open server={base} signed_in=false reason=no_token {timing}");
            Err(OpenError::NotSignedIn)
        }
        Resumed::Opened(session) => {
            log::info!("pharos: open server={base} signed_in=true {timing}");
            spawn_forever(keep_media_token(session.api().clone()));
            Ok(Open {
                session,
                conn: Connection { closed },
                server_schema,
            })
        }
        Resumed::Refused => {
            log::info!("pharos: open server={base} signed_in=false reason=token_refused {timing}");
            Err(OpenError::NotSignedIn)
        }
        Resumed::RefusedNotForgotten => {
            log::warn!(
                "pharos: open server={base} signed_in=false reason=token_refused_not_forgotten {timing}"
            );
            Err(OpenError::NotSignedInTokenKept)
        }
        Resumed::RefusedNotDurable => {
            log::warn!(
                "pharos: open server={base} signed_in=false reason=token_refused_not_durable {timing}"
            );
            Err(OpenError::NotSignedInTokenKept)
        }
        Resumed::Superseded => {
            log::info!(
                "pharos: open server={base} signed_in=unknown reason=token_replaced_during_resume {timing}"
            );
            Err(OpenError::Resume(
                "the device token was replaced while it was resumed".to_owned(),
            ))
        }
        Resumed::Failed(e) => {
            log::warn!("pharos: open resume failed server={base} error={e} {timing}");
            Err(OpenError::Resume(e))
        }
    }
}

/// The phone's side of [`offline_video::resume_session`]: the token file
/// and the server's resume over `open`'s socket.
struct PhoneResumer<'a> {
    client: &'a bootstrap::Client,
    closed: &'a Closed,
    call: &'a CallInfo,
}

impl offline_video::Resumer for PhoneResumer<'_> {
    type Api = NativeApi;
    type Error = String;

    fn load_token(&self) -> Option<String> {
        android::load_token()
    }

    fn resume<'a>(
        &'a self,
        token: &'a str,
    ) -> futures_util::future::LocalBoxFuture<'a, Result<NativeApi, ResumeError<String>>> {
        Box::pin(async move {
            match android::resume(self.client, self.closed, self.call, token).await {
                Ok(session) => Ok(NativeApi::new(&session)),
                Err(NetError::Client(e)) if e.needs_sign_in() => Err(ResumeError::Refused),
                Err(e) => Err(ResumeError::Failed(e.to_string())),
            }
        })
    }

    fn forget_token(&self, refused: &str) -> offline_video::TokenDropped {
        use super::token_file::{self, Ended};
        match android::forget_refused_token(refused, None) {
            Ended::Changed => offline_video::TokenDropped::Replaced,
            Ended::Unsafe { .. } => offline_video::TokenDropped::Unsafe,
            Ended::Forgotten(token_file::Forgotten::NotDurable(why)) => {
                log::warn!(
                    "pharos: resume token forget verdict=not_durable reason=removal_not_synced why={why}"
                );
                offline_video::TokenDropped::GoneNotDurable
            }
            Ended::Forgotten(token_file::Forgotten::Durable) | Ended::Marked(_) => {
                offline_video::TokenDropped::Gone
            }
        }
    }
}

/// Why `open`'s socket closed, once it has.
pub async fn closed(conn: &mut Connection) -> String {
    while !conn.closed.get() {
        sleep_ms(500).await;
    }
    "connection closed".into()
}

/// `Bootstrap.login` on a fresh socket (the one `open` made is closed by the
/// server's sign-in deadline while the form shows); the device token it
/// returns is stored for `open` to resume with.
pub async fn sign_in(name: &str, password: &str) -> SignInReply {
    let base = server();
    let (client, system, closed) = match android::connect(&base).await {
        Ok(link) => link,
        Err(e) => return SignInReply::Failed(e),
    };
    spawn_forever(system);
    let call = CallInfo::default();
    match android::login(&client, &closed, &call, name, password).await {
        Ok(token) => match android::store_token(&token) {
            Ok(()) => {
                log::info!("pharos: sign_in ok server={base}");
                SignInReply::Status {
                    status: 204,
                    retry_after: None,
                }
            }
            Err(e) => SignInReply::Failed(format!("could not keep the sign-in: {e}")),
        },
        Err(NetError::Client(pharos_client::ClientError::Api { kind, .. })) => {
            log::info!("pharos: sign_in refused kind={kind}");
            SignInReply::Status {
                status: tv_page::login_status(kind),
                retry_after: None,
            }
        }
        Err(e) => SignInReply::Failed(e.to_string()),
    }
}

/// The TV signs in by Quick Connect too.
pub fn offers_quick_connect() -> bool {
    true
}

/// Sign in by Quick Connect: show each code minted, and answer as a
/// password sign-in does once one is approved.
pub async fn quick_connect(mut show_code: impl FnMut(String) + 'static) -> SignInReply {
    let base = server();
    let call = CallInfo::default();
    match android::quick_connect_sign_in(&base, &call, |code| show_code(code.to_owned())).await {
        Ok(signed) => match android::store_token(&signed.token) {
            Ok(()) => {
                log::info!("pharos: sign_in ok via=quick_connect server={base}");
                SignInReply::Status {
                    status: 204,
                    retry_after: None,
                }
            }
            Err(e) => SignInReply::Failed(format!("could not keep the sign-in: {e}")),
        },
        Err(e) => SignInReply::Failed(e),
    }
}

/// Forget the device token. The server keeps the session until it lapses
/// or is revoked from another device.
pub async fn sign_out() -> SignOutReply {
    android::forget_token().reply()
}

/// GET a same-server path as text, with the device token in a header.
pub async fn get_text(url: &str) -> Result<String, (Option<u16>, String)> {
    let (status, _, body) = fetch_server(url, &[]).await.map_err(|e| (None, e))?;
    if !(200..300).contains(&status) {
        return Err((Some(status), format!("HTTP {status}")));
    }
    String::from_utf8(body).map_err(|e| (None, e.to_string()))
}

pub const SLEEP_IS_REAL: bool = true;

pub async fn sleep_ms(ms: u32) {
    tokio::time::sleep(std::time::Duration::from_millis(u64::from(ms))).await;
}

pub fn set_title(_title: &str) {}

/// The page's path, its query left off: routing reads this, as it reads
/// `location.pathname` on the web.
pub fn current_path() -> String {
    super::route::split_query(lock(&PATHS).current())
        .0
        .to_owned()
}

/// The whole address on top, query included.
fn current_address() -> String {
    lock(&PATHS).current().to_owned()
}

pub fn push(path: &str) {
    lock(&PATHS).push(path);
    run(format!(
        "history.pushState('pharos', '', {});",
        js_str(path)
    ));
}

/// A newer server's reload has nothing to reload: the app is the build
/// installed, so the page offers no Reload.
pub fn can_reload() -> bool {
    false
}

/// The TV's remote sets the volume, so the app stays at full and draws no
/// volume control of its own.
pub fn owns_volume() -> bool {
    false
}

pub fn reload() {}

pub fn replace(path: &str) {
    lock(&PATHS).replace(path);
    run(format!(
        "history.replaceState(history.state, '', {});",
        js_str(path)
    ));
}

pub fn on_a_control(_evt: &dioxus::prelude::MouseEvent) -> bool {
    false
}

pub fn swallow_next_context_menu() {}

/// Back to the page before, when the app pushed one; its `popstate` comes
/// through the bridge as the remote's Back does.
pub fn go_back() -> bool {
    let can = lock(&PATHS).can_go_back();
    if can {
        run("history.back();".into());
    }
    can
}

/// An Escape listener, removed on drop.
pub struct EscapeWatch(u64);

impl Drop for EscapeWatch {
    fn drop(&mut self) {
        unlisten(self.0);
    }
}

pub fn on_escape(on_escape: impl FnMut() + 'static) -> EscapeWatch {
    EscapeWatch(listen(Listener::Escape(Box::new(on_escape))))
}

/// A `popstate` listener, removed on drop.
pub struct PopState(u64);

impl Drop for PopState {
    fn drop(&mut self) {
        unlisten(self.0);
    }
}

pub fn on_pop_state(on_path: impl FnMut(String) + 'static) -> PopState {
    PopState(listen(Listener::Pop(Box::new(on_path))))
}

/// A Back guard, removed on drop.
pub struct BackWatch(u64);

impl Drop for BackWatch {
    fn drop(&mut self) {
        unlisten(self.0);
    }
}

/// A listener for the remote's Back at the first page, removed on drop.
pub struct BackAtRoot(u64);

impl Drop for BackAtRoot {
    fn drop(&mut self) {
        unlisten(self.0);
    }
}

/// Ask `on_back` first when the remote's Back arrives: answering `true`
/// takes it, so the page stays where it is and no `popstate` listener hears
/// it. The player's remote scrub uses this to drop its preview in place
/// (B907) instead of leaving the player.
pub fn on_back(on_back: impl FnMut() -> bool + 'static) -> BackWatch {
    BackWatch(listen(Listener::Back(Box::new(on_back))))
}

/// Call `on_back` when the remote's Back is pressed at the first page. It
/// answers whether it used the press (closing the player, say); when no
/// listener does, the app goes to the background, as Android's own Back
/// would have.
/// A listener for media elements' `timeupdate`s, removed on drop.
pub struct TimeUpdates(u64);

impl Drop for TimeUpdates {
    fn drop(&mut self) {
        unlisten(self.0);
    }
}

/// Call `on_tick` with the element's id on each media `timeupdate`, at most
/// once a second per element. The bridge keeps them from Dioxus, whose
/// events each hold the WebView until Rust answers.
pub fn on_time_update(on_tick: impl FnMut(&str) + 'static) -> TimeUpdates {
    TimeUpdates(listen(Listener::Tick(Box::new(on_tick))))
}

pub fn on_back_at_root(on_back: impl FnMut() -> bool + 'static) -> BackAtRoot {
    BackAtRoot(listen(Listener::Root(Box::new(on_back))))
}

/// Send the app to the background (`Activity.moveTaskToBack`), as Back at
/// the first page does in any Android app.
fn leave_app() {
    let left: Result<(), String> = {
        let ctx = ndk_context::android_context();
        // SAFETY: tao put the process's JavaVM and the activity in the
        // context at start-up, and both live as long as the app.
        let vm = unsafe { jni::JavaVM::from_raw(ctx.vm().cast()) };
        vm.attach_current_thread_for_scope(|env| -> Result<(), jni::errors::Error> {
            let raw: jni::sys::jobject = ctx.context().cast();
            let activity = unsafe { env.as_cast_raw::<jni::objects::JObject>(&raw)? };
            env.call_method(
                &activity,
                jni::jni_str!("moveTaskToBack"),
                jni::jni_sig!("(Z)Z"),
                &[true.into()],
            )?;
            Ok(())
        })
        .map_err(|e| e.to_string())
    };
    match left {
        Ok(()) => log::info!("pharos: back at root action=leave"),
        Err(e) => log::warn!("pharos: back at root leave failed error={e}"),
    }
}

/// The WebView answers `maybe` for HLS but does not play it well; hls.js
/// over MSE does (spike 0).
pub fn plays_hls() -> bool {
    false
}

pub fn has_mse() -> bool {
    true
}

/// See [`tv_page::DEFAULT_MSE_ENGINE`].
pub fn default_mse_engine() -> super::playback::MseEngine {
    tv_page::DEFAULT_MSE_ENGINE
}

/// The Rust engine plays in the page when asked for; hls.js stands in for
/// the WebView's own HLS (B1366, V1336).
pub fn hls_engine_used(picked: Engine) -> Option<(Engine, &'static str)> {
    tv_page::hls_engine_used(picked)
}

/// What the WebView decodes, as `open` probed it, with no container the
/// server can play directly (`tv_page::NO_DIRECT_PLAY`).
///
/// Before the probe answers (or if it failed) this is still HLS-only: an
/// empty container list would tell the server any container direct-plays,
/// and the WebView cannot seek a direct stream through the proxy.
pub fn capabilities() -> Capabilities {
    lock(&CAPS).clone().unwrap_or_else(|| Capabilities {
        containers: vec![tv_page::NO_DIRECT_PLAY.to_owned()],
        ..Capabilities::default()
    })
}

/// Ask the WebView once which codecs MSE and `<video>` take, for
/// `capabilities`.
async fn probe_capabilities() {
    let asked = RefCell::new(std::collections::BTreeSet::new());
    let note = |mime: &str| {
        asked.borrow_mut().insert(mime.to_owned());
        false
    };
    let _ = super::playback::capabilities(note, note);
    let note_true = |mime: &str| {
        asked.borrow_mut().insert(mime.to_owned());
        true
    };
    let _ = super::playback::capabilities(note_true, note_true);
    let mimes: Vec<String> = asked.into_inner().into_iter().collect();
    let script = format!(
        "const v = document.createElement('video'); \
         const out = {{}}; \
         for (const m of {}) {{ \
           const mse = !!(window.MediaSource && MediaSource.isTypeSupported(m)); \
           out[m] = [mse, v.canPlayType(m) !== '']; \
         }} \
         return out;",
        serde_json::to_string(&mimes).unwrap_or_else(|_| "[]".into())
    );
    let answers: HashMap<String, (bool, bool)> = match page_eval(&script).join().await {
        Ok(a) => a,
        Err(e) => {
            log::warn!("pharos: capabilities probe failed error={e}");
            return;
        }
    };
    let answer = |mime: &str| answers.get(mime).copied().unwrap_or_default();
    let mut caps = super::playback::capabilities(|m| answer(m).0 || answer(m).1, |m| answer(m).1);
    caps.containers = vec![tv_page::NO_DIRECT_PLAY.to_owned()];
    // The WebView's hls.js plays the copy surface's variable-length fMP4
    // segments; the server still decides per source whether to offer it.
    caps.copy_surface = true;
    log::info!(
        "pharos: capabilities video={} audio={} containers={}",
        caps.video_codecs.join(","),
        caps.audio_codecs.join(","),
        caps.containers.join(",")
    );
    *lock(&CAPS) = Some(caps);
}

/// The media element `id` as its last event left it, and how long ago.
fn media(id: &str) -> Option<(tv_page::Media, f64)> {
    lock(&MEDIA)
        .get(id)
        .map(|(media, at)| (media.clone(), now_ms() - at))
}

pub fn position_ms(video_id: &str) -> u64 {
    media(video_id).map_or(0, |(m, ago)| m.position_ms(ago))
}

pub fn ended(video_id: &str) -> bool {
    media(video_id).is_some_and(|(m, _)| m.ended)
}

pub fn has_data(video_id: &str) -> bool {
    media(video_id).is_some_and(|(m, _)| m.has_data())
}

pub fn media_state(video_id: &str) -> MediaState {
    media(video_id).map_or_else(MediaState::default, |(m, ago)| MediaState {
        position_ms: m.position_ms(ago),
        duration_ms: m.duration_ms(),
        paused: m.paused,
        volume: m.vol,
        muted: m.muted,
        loading: super::playback::is_loading(m.seeking, m.ready, m.paused, m.ended),
        video_width: m.w,
        video_height: m.h,
    })
}

/// Run `body` with `v` bound to the media element `id`, when it exists.
fn on_media(id: &str, body: &str) {
    run(format!(
        "const v = document.getElementById({}); if (v) {{ {body} }}",
        js_str(id)
    ));
}

pub fn autoplay_blocked() -> bool {
    false
}

#[allow(clippy::cast_precision_loss)]
pub fn seek_ms(video_id: &str, ms: u64) {
    // Seen at once, before the element's `seeking` comes back.
    if let Some((media, at)) = lock(&MEDIA).get_mut(video_id) {
        media.pos = ms as f64 / 1000.0;
        *at = now_ms();
    }
    on_media(
        video_id,
        &format!("v.currentTime = {};", ms as f64 / 1000.0),
    );
}

/// Play if paused, else pause. A refused `play()` leaves it paused, which
/// the controls then show.
pub fn toggle_play(video_id: &str) {
    on_media(
        video_id,
        "if (v.paused) { v.play().catch((e) => console.warn('pharos: play() refused', e)); } else { v.pause(); }",
    );
}

pub fn play(video_id: &str) {
    on_media(
        video_id,
        "v.play().catch((e) => console.warn('pharos: play() refused', e));",
    );
}

pub fn pause(video_id: &str) {
    on_media(video_id, "v.pause();");
}

pub fn set_rate(video_id: &str, rate: f64) {
    if rate.is_finite() {
        on_media(video_id, &format!("v.playbackRate = {rate};"));
    }
}

pub fn set_speed(_video_id: &str, _rate: f64) {}

pub fn speed(_video_id: &str) -> f64 {
    1.0
}

pub fn unix_ms() -> i64 {
    wall_clock_ms() as i64
}

pub fn set_volume(video_id: &str, volume: f64, muted: bool) {
    let volume = if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        1.0
    };
    on_media(
        video_id,
        &format!("v.volume = {volume}; v.muted = {muted};"),
    );
}

/// Puts the text track whose `<track id>` is `track_id` in `mode`, and every
/// other track off. The `<track>` may mount just after the effect that asks,
/// so a missing one is looked for again for up to 2 s.
fn set_text_track(video_id: &str, track_id: Option<&str>, mode: &str) {
    run(format!(
        "const vid = {vid}, want = {want}, mode = {mode};
const apply = (left) => {{
  const v = document.getElementById(vid);
  const tracks = v ? [...v.textTracks] : [];
  if (want !== null && !tracks.some((t) => t.id === want)) {{
    if (left > 0) setTimeout(() => apply(left - 1), 100);
    return;
  }}
  for (const t of tracks) t.mode = t.id === want ? mode : 'disabled';
}};
apply(20);",
        vid = js_str(video_id),
        want = track_id.map_or_else(|| "null".to_owned(), js_str),
        mode = js_str(mode),
    ));
}

/// Shows the text track whose `<track id>` is `track_id`, hiding the rest;
/// `None` hides them all. The WebView draws the cues itself.
pub fn show_text_track(video_id: &str, track_id: Option<&str>) {
    set_text_track(video_id, track_id, "showing");
}

pub fn lift_cues_as_shown(_video_id: &str) {}

pub fn relift_cues(_video_id: &str) {}

/// Loads the text track `track_id` without drawing it, every other off.
pub fn hide_text_track(video_id: &str, track_id: &str) {
    set_text_track(video_id, Some(track_id), "hidden");
}

/// The Rust subtitle driver's handle; the host has no canvas.
pub struct RustSubtitles;

pub async fn rust_subtitles(
    _video_id: &str,
    _vtt_url: &str,
    _report: std::rc::Rc<dyn Fn(super::subtitles::FallbackReason)>,
) -> Result<RustSubtitles, super::subtitles::FallbackReason> {
    Err(super::subtitles::FallbackReason::NoWebgl2)
}

/// Whether the player's control bar shows, for the styled canvas's lift.
static STYLED_CONTROLS_VISIBLE: AtomicBool = AtomicBool::new(false);

/// Moves the styled canvas clear of the control bar while it shows (B634),
/// by the web build's rule; signs are not held still on the TV yet.
pub fn set_subtitle_controls_visible(visible: bool) {
    STYLED_CONTROLS_VISIBLE.store(visible, Ordering::Relaxed);
    lift_styled_subtitles();
}

fn lift_styled_subtitles() {
    let measure = page_eval(tv_page::STYLED_LIFT_MEASURE_JS);
    spawn_detached(async move {
        let Ok(Some([canvas_bottom, player_bottom, bar_height])) =
            measure.join::<Option<[f64; 3]>>().await
        else {
            return;
        };
        let lift = super::subtitles::styled_lift(
            STYLED_CONTROLS_VISIBLE.load(Ordering::Relaxed),
            false,
            canvas_bottom,
            player_bottom,
            bar_height,
        );
        run(tv_page::styled_lift_set_js(lift));
    });
}

pub fn refresh_subtitle_delay(_video_id: &str) {}
pub fn set_subtitle_delay(_video_id: &str, _delay_ms: i64) {}

/// Resolves once the video knows its picture size, or after 45 s.
pub async fn video_metadata(video_id: &str) {
    for _ in 0..450 {
        if media(video_id).is_some_and(|(m, _)| m.ready >= 1) {
            return;
        }
        sleep_ms(100).await;
    }
}

/// A styled-subtitle run JASSUB draws in the page (B1216).
pub struct StyledSubtitles {
    video_id: String,
    run: u64,
}

impl StyledSubtitles {
    /// The renderer's own skipped and drawn frames, as the page's last media
    /// message for the video carried them.
    pub fn frames(&self) -> Option<super::playback::RendererFrames> {
        let (m, _) = media(&self.video_id)?;
        Some(super::playback::RendererFrames {
            skipped: m.sub_skipped?,
            drawn: m.sub_drawn?,
        })
    }
}

impl Drop for StyledSubtitles {
    fn drop(&mut self) {
        log::info!("pharos: styled subtitles run={} action=stop", self.run);
        run(tv_page::styled_stop_js(self.run));
    }
}

static NEXT_STYLED: AtomicU64 = AtomicU64::new(1);

/// Starts JASSUB on `<video id=video_id>` for the styled script at `url`,
/// as the web build does, and tells `report` once it is ready or why not.
pub async fn styled_subtitles(
    video_id: &str,
    url: &str,
    fonts: &[String],
    report: std::rc::Rc<dyn Fn(Result<(), String>)>,
) -> Result<StyledSubtitles, String> {
    let id = NEXT_STYLED.fetch_add(1, Ordering::Relaxed);
    let script = tv_page::styled_start_js(
        video_id,
        url,
        fonts,
        &super::playback::SUBTITLE_FONT_PACK,
        id,
    );
    log::info!(
        "pharos: styled subtitles run={id} action=start fonts={}",
        fonts.len()
    );
    let eval = page_eval(&script);
    let at = now_ms();
    spawn_detached(async move {
        let answer = match eval.join::<String>().await {
            Ok(answer) => answer,
            Err(e) => format!("failed: eval {e}"),
        };
        let took_ms = now_ms() - at;
        // A paused video's answer adds ` paused_redraw=ok`.
        if let Some(paused_redraw) = answer.strip_prefix("ready") {
            log::info!(
                "pharos: styled subtitles run={id} outcome=ready took_ms={took_ms:.0}{paused_redraw}"
            );
            // The canvas is new: give it the lift the bar already has.
            lift_styled_subtitles();
            report(Ok(()));
        } else {
            let why = answer
                .strip_prefix("failed: ")
                .unwrap_or(&answer)
                .to_owned();
            log::warn!(
                "pharos: styled subtitles run={id} outcome=failed took_ms={took_ms:.0} error={why}"
            );
            report(Err(why));
        }
    });
    Ok(StyledSubtitles {
        video_id: video_id.to_owned(),
        run: id,
    })
}

/// The video's dropped and total frame counts; the host has no video.
pub fn video_quality(video_id: &str) -> Option<(u64, u64)> {
    media(video_id).map(|(m, _)| (m.dropped, m.frames))
}

pub fn page_visible() -> bool {
    true
}

/// Where the media `id` has data up to from its play head, as the page's
/// last event for it said (B1386); 0 when none does or it is gone.
pub fn buffered_to_ms(id: &str) -> u64 {
    media(id).map_or(0, |(m, _)| m.buffered_to_ms())
}

pub fn element_width(id: &str) -> f64 {
    lock(&WIDTHS).get(id).copied().unwrap_or(0.0)
}

pub fn element_size(_id: &str) -> (f64, f64) {
    (0.0, 0.0)
}

pub fn viewport() -> (f64, f64) {
    *lock(&VIEWPORT)
}

pub fn key_on_itself(_evt: &dioxus::prelude::KeyboardEvent, _class: &str) -> bool {
    false
}

pub fn on_a_button(_evt: &dioxus::prelude::PointerEvent) -> bool {
    false
}

pub fn capture_pointer(_evt: &dioxus::prelude::PointerEvent) {}

/// `sessionStorage`'s twin: kept while the app runs.
pub fn session_get(key: &str) -> Result<Option<String>, String> {
    Ok(lock(&SESSION).get(key).cloned())
}

pub fn session_set(key: &str, value: &str) -> Result<(), String> {
    lock(&SESSION).insert(key.to_owned(), value.to_owned());
    Ok(())
}

pub fn toggle_fullscreen() {}

/// The TV app always fills the screen: it has no fullscreen to toggle, so
/// the player offers no button for it (B1339).
pub fn fullscreen_supported() -> bool {
    false
}

pub fn page_origin() -> String {
    String::new()
}

pub async fn copy_text(_text: &str) -> bool {
    false
}

pub fn exit_page_fullscreen() {}

pub fn leave_fullscreen_on_escape() -> bool {
    false
}

pub fn escape_claimed() -> bool {
    false
}

pub fn pip_supported() -> bool {
    false
}

pub fn toggle_pip(_id: &str) {}

/// No WebXR here (spec 022 US3).
pub async fn vr_supported() -> bool {
    false
}

pub fn enter_vr(
    _id: &str,
    _packing: pharos_client::api::Stereo,
    _screen: (f64, f64),
    _on_select: std::rc::Rc<dyn Fn()>,
) {
}

pub fn exit_vr() {}

/// Focuses the text field `id` and selects all of it; on a TV that brings
/// up the remote's keyboard (FR-602).
pub fn select_field(id: &str) {
    run(format!(
        "const el = document.getElementById({}); if (el) {{ el.focus(); if (el.select) el.select(); }}",
        js_str(id)
    ));
}

/// Move the focus to `to` when it is inside `within` (B1031): the compact
/// player's picture hands it to the stage bar.
pub fn focus_out_of(within: &str, to: &str) {
    run(format!(
        "const a = document.activeElement; const w = document.getElementById({}); \
         const t = document.getElementById({}); \
         if (a && w && t && w.contains(a)) t.focus({{preventScroll: true}});",
        js_str(within),
        js_str(to)
    ));
}

pub fn focus_by_id(id: &str) {
    run(format!(
        "const el = document.getElementById({}); if (el) el.focus();",
        js_str(id)
    ));
}

/// Give the focus to `to`, a card that just appeared over the video (Skip
/// intro, Up Next), when the remote is on the picture, the seek bar or the
/// control row, or the focus went with a card this one replaced: not while
/// it scrubs or the settings sheet is open, nor from the queue or the
/// invite panel (B1342). When `keep` was the last control focused (the
/// pill's Cancel, as the pill grows into the full card), `keep` takes it
/// instead, so OK still does what it did. The page applies a render's DOM
/// edits on its own schedule, so the card may not be there yet: a few
/// tries, a frame apart. Every outcome is logged, a skip with its reason
/// and where the focus was.
pub fn focus_card(within: &str, to: &str, keep: &str) {
    run(format!(
        "{CARD_WATCH} \
         const w = document.getElementById({}); const to = {}; const keep = {}; \
         const what = (a) => !a ? 'none' : (a.tagName + (a.id ? '#' + a.id : '') + \
           (a.className && a.className.baseVal === undefined ? '.' + String(a.className).split(' ')[0] : '')); \
         const go = (n) => {{ \
           const t = document.getElementById(keep && window.__pharosLastFocus === keep && \
             Date.now() - (window.__pharosCardGoneAt || 0) < 1000 ? keep : to); \
           if (!t) {{ \
             if (n > 0) {{ setTimeout(() => go(n - 1), 50); return; }} \
             console.info('pharos: card focus skipped to=' + to + ' reason=missing'); return; \
           }} \
           const a = document.activeElement; \
           const lost = !a || a === document.body; \
           const scrubbing = !!document.querySelector('.pharos-seek.is-scrubbing'); \
           const sheet = !!document.querySelector('.pharos-control-menus.is-open'); \
           const bar = a && a.closest && (a.closest('.pharos-control-row') || a.closest('.pharos-seek')) && \
             !a.closest('.pharos-control-menus'); \
           const reason = !w ? 'no_player' : scrubbing ? 'scrubbing' : sheet ? 'sheet_open' : \
             (lost || a === w || bar) ? '' : 'focus_elsewhere'; \
           if (reason) {{ \
             console.info('pharos: card focus skipped to=' + t.id + ' reason=' + reason + ' from=' + what(a)); \
             return; \
           }} \
           t.focus({{preventScroll: true}}); \
           console.info('pharos: card focus to=' + t.id + ' from=' + what(a)); \
         }}; go(4);",
        js_str(within),
        js_str(to),
        js_str(keep)
    ));
}

/// Remembers the id of the last focused element, so a card that replaces
/// another can tell which of its buttons the remote was on (B1342).
const CARD_WATCH: &str = "if (!window.__pharosFocusWatch) { window.__pharosFocusWatch = true; \
  document.addEventListener('focusin', (e) => { if (!window.__pharosRefocusing) \
  window.__pharosLastFocus = (e.target && e.target.id) || ''; }, true); }";

/// Put the focus on `to` when it was lost with a removed element (a card
/// that closed under it), so the remote keeps a place (B1342). The card's
/// node may go after this runs, so it looks again a frame or two later.
/// That focus is not the viewer's choice, so it leaves the remembered id
/// alone: a pill's Cancel survives into the card that replaces it.
/// With `up_next_gone` it also stamps the time an Up Next card went, and
/// `focus_card` keeps the remembered button only within a second of it:
/// the pill-to-card swap, not an Up Next that a seek hid long before this
/// one. Skip leaves the stamp alone, so its comings and goings cannot
/// revive a stale Cancel.
pub fn refocus_if_lost(to: &str, up_next_gone: bool) {
    run(format!(
        "{} \
         const back = () => {{ const a = document.activeElement; \
           const t = document.getElementById({}); \
           if (t && (!a || a === document.body)) {{ window.__pharosRefocusing = true; \
             try {{ t.focus({{preventScroll: true}}); }} finally {{ window.__pharosRefocusing = false; }} }} }}; \
         back(); setTimeout(back, 50); setTimeout(back, 200);",
        if up_next_gone { "window.__pharosCardGoneAt = Date.now();" } else { "" },
        js_str(to)
    ));
}

/// Move the focus to the first control shown inside `within`: the remote
/// lands on the player's settings sheet as it opens (B1338).
pub fn focus_first_in(within: &str) {
    run(format!(
        "const w = document.getElementById({}); \
         const t = w && [...w.querySelectorAll('button:not([disabled]), select:not([disabled])')] \
           .find((el) => el.getBoundingClientRect().width > 0); \
         if (t) t.focus({{preventScroll: true}});",
        js_str(within)
    ));
}

/// A key listener, removed on drop.
pub struct KeyListener(u64);

impl Drop for KeyListener {
    fn drop(&mut self) {
        unlisten(self.0);
    }
}

/// Every key, text fields included. The page's script has already decided
/// what the WebView does with it (`tv_page::script_takes`), so the answer
/// only stops the mode keys from hearing it, as `preventDefault` does on
/// the web.
pub fn on_key(on_key: impl FnMut(&str, bool, bool) -> bool + 'static) -> KeyListener {
    KeyListener(listen(Listener::App(Box::new(on_key))))
}

/// Plain keys outside a text field that no app-wide listener took.
pub fn on_mode_key(on_key: impl FnMut(&str) -> bool + 'static) -> KeyListener {
    KeyListener(listen(Listener::Mode(Box::new(on_key))))
}

/// Move the focus in `dir` (spec 011 spatial focus). The rects come back in
/// one eval; `keymap::pick` chooses, as on the web, and a second eval
/// focuses. True at once: the page's script already kept the arrow from
/// the WebView's own navigation.
pub fn move_focus(dir: super::keymap::Dir) -> bool {
    spawn_detached(async move {
        if let Err(e) = move_focus_now(dir).await {
            log::warn!("pharos: keys: move failed error={e}");
        }
    });
    true
}

/// Enter on the focused control: the WebView clicks it itself, since the
/// page's script leaves Enter alone.
pub fn activate_focused() -> bool {
    true
}

pub fn press_key_action(_name: &str) -> bool {
    false
}

pub fn step_tab(_step: i8) -> bool {
    false
}

pub fn focus_arrival(id: &str) {
    run(format!(
        "const a = document.activeElement; \
         if (!(a && a.closest('main'))) {{ \
           const el = document.getElementById({}); \
           const t = el && (el.matches({targets}) ? el : el.querySelector({targets})); \
           if (t) t.focus({{preventScroll: true}}); \
         }}",
        js_str(id),
        targets = js_str(KEY_TARGETS),
    ));
}

pub fn focus_key_area(_name: &str) -> bool {
    false
}

/// Press `key` on the page's player when the focus is outside it (B618).
/// Decided from where the focus was as the key went down; the player's
/// keydown handler then takes the forwarded key, and the bridge hears it
/// again from inside the player, so it is not forwarded twice.
pub fn forward_to_player(key: &str) -> bool {
    if !tv_page::forwards_to_player(key, *lock(&KEY_AT)) {
        return false;
    }
    run(format!(
        "const p = document.querySelector('#pharos-player, .pharos-listen'); \
         if (p) {{ \
           p.focus({{ preventScroll: true }}); \
           const key = {key}; \
           p.dispatchEvent(new KeyboardEvent('keydown', {{ key, bubbles: true, cancelable: true, \
             shiftKey: key !== key.toLowerCase() }})); \
         }}",
        key = js_str(key)
    ));
    true
}

pub fn key_action_shown(_name: &str) -> bool {
    true
}

pub fn key_tabs_shown() -> bool {
    true
}

pub fn key_area_shown(_name: &str) -> bool {
    true
}

pub fn focus_in_area(_name: &str) -> bool {
    false
}

pub fn dialog_open() -> bool {
    false
}

pub struct ModalHold;

impl ModalHold {
    pub fn capture() -> Self {
        Self
    }

    pub fn engage(&mut self, _root: &str) {}
}

/// The remote's next and previous keys' listener, removed on drop.
pub struct TrackSkips(u64);

impl Drop for TrackSkips {
    fn drop(&mut self) {
        unlisten(self.0);
    }
}

/// Call `on_skip` for the remote's next and previous keys (FR-609), from
/// anywhere in the app, for whichever player is on show; its answer is
/// whether it took the press.
pub fn on_track_skip(
    on_skip: impl FnMut(super::watch_view::Skip, &'static str) -> bool + 'static,
) -> TrackSkips {
    TrackSkips(listen(Listener::Skip(Box::new(on_skip))))
}

pub fn offer_track_skips(_previous: bool, _next: bool) {}

/// What the shared UI reads as this device: a TV.
pub fn user_agent() -> String {
    tv_page::USER_AGENT.to_owned()
}

/// No keyboard shortcut opens the palette on a TV: the banner's Search
/// button does (FR-602).
pub fn palette_keys() -> &'static str {
    ""
}

pub fn now_ms() -> f64 {
    static START: LazyLock<std::time::Instant> = LazyLock::new(std::time::Instant::now);
    START.elapsed().as_secs_f64() * 1000.0
}

pub fn wall_clock_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_millis() as f64)
}

/// The hour and minute of `epoch_ms`, in UTC. Only tests render on the
/// host, and they have no locale to follow.
pub fn local_time(epoch_ms: f64) -> Option<String> {
    let minutes = (epoch_ms / 60_000.0) as u64;
    Some(format!("{:02}:{:02}", minutes / 60 % 24, minutes % 60))
}

pub fn spawn_detached(fut: impl std::future::Future<Output = ()> + 'static) {
    spawn_forever(fut);
}

/// A browse grid's scroll sentinel, watched by an `IntersectionObserver` in
/// the page (B1028); the observer is disconnected on drop.
pub struct SentinelWatch {
    watch: u64,
    stopped: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for SentinelWatch {
    fn drop(&mut self) {
        self.stopped
            .store(true, std::sync::atomic::Ordering::Relaxed);
        run(tv_page::unwatch_sentinel_js(self.watch));
    }
}

/// The Android app keeps the WebView's own lazy loading: a TV's RAM is too
/// tight to decode posters further ahead.
pub fn lead_lazy_art() {}

/// Call `on_visible` each time one of the elements with `ids` comes into
/// view, as the browser's observer does, so a grid loads its next page on
/// scroll instead of only from "Show more".
pub fn watch_sentinel(
    ids: &[&str],
    mut on_visible: impl FnMut() + 'static,
) -> Option<SentinelWatch> {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    static NEXT_SENTINEL: AtomicU64 = AtomicU64::new(0);
    let watch = NEXT_SENTINEL.fetch_add(1, Ordering::Relaxed);
    let script = tv_page::watch_sentinel_js(watch, ids);
    let stopped = std::sync::Arc::new(AtomicBool::new(false));
    let live = stopped.clone();
    spawn_detached(async move {
        let mut seen = page_eval(&script);
        let mut fired = 0u32;
        loop {
            match seen.recv::<bool>().await {
                Ok(true) => {
                    if live.load(Ordering::Relaxed) {
                        continue;
                    }
                    fired = fired.saturating_add(1);
                    log::debug!("pharos: sentinel seen watch={watch} fired={fired}");
                    on_visible();
                }
                Ok(false) => break,
                Err(e) => {
                    log::warn!(
                        "pharos: sentinel watch failed watch={watch} fired={fired} error={e}"
                    );
                    return;
                }
            }
        }
        log::debug!("pharos: sentinel watch ended watch={watch} fired={fired}");
    });
    Some(SentinelWatch { watch, stopped })
}

pub struct ShiftWheel;

pub fn on_shift_wheel(_on_turn: impl FnMut(f64) + 'static) -> ShiftWheel {
    ShiftWheel
}

pub struct RailGestures;

pub fn rail_gestures() -> RailGestures {
    RailGestures
}

/// Where the browse grid on the page shown stands, as the bridge last said
/// (FR-603): the tile with the focus, else the first in view. The page's
/// layout cannot be read synchronously here, so the bridge sends it as the
/// scroll or focus settles.
pub fn first_visible_tile() -> Option<u32> {
    let here = current_path();
    lock(&GRID_PLACE)
        .as_ref()
        .filter(|(path, _, _)| *path == here)
        .map(|(_, tile, _)| *tile)
}

pub fn tile_in_view(_at: u32) -> bool {
    false
}

/// Scrolls the browse tile at `at` to the top of the page and focuses it
/// (B1028). The page answers later, so this says `true`: the grid asks only
/// for a tile it has rendered, and a miss is logged here instead.
pub fn scroll_to_tile(at: u32) -> bool {
    let script = tv_page::scroll_to_tile_js(at, next_grid_seq());
    spawn_detached(async move {
        match page_eval(&script).join::<bool>().await {
            Ok(true) => log::debug!("pharos: grid jump tile={at} placed=true"),
            Ok(false) => log::warn!("pharos: grid jump tile={at} placed=false reason=not_in_page"),
            Err(e) => log::warn!("pharos: grid jump tile={at} placed=false error={e}"),
        }
    });
    true
}

/// The WebView answers only through an async eval, so the position is not
/// read here and Back keeps the WebView's own.
pub fn scroll_y() -> Option<f64> {
    None
}

pub fn scroll_to_y(y: f64) {
    run(format!("window.scrollTo(0,{y})"));
}

/// The WebView is driven by the remote's own focus moves; arrows already
/// move between choices there.
pub fn step_radio(_step: i32) -> bool {
    false
}

pub fn scroll_to_top() {
    run(tv_page::SCROLL_TO_TOP_JS.to_owned());
}

pub fn tile_top(at: u32) -> Option<f64> {
    let here = current_path();
    lock(&GRID_PLACE)
        .as_ref()
        .filter(|(path, tile, _)| *path == here && *tile == at)
        .map(|(_, _, top)| *top)
}

pub fn stage_arrival(_again: bool) {}

/// Puts the grid's tile `at` back where it was and focuses it (FR-603).
/// The page answers later: true means asked, and a tile not in the page
/// logs `placed=false`.
pub fn scroll_tile_to(at: u32, top: f64) -> bool {
    let script = tv_page::scroll_tile_to_js(at, top, next_grid_seq());
    spawn_detached(async move {
        match page_eval(&script).join::<bool>().await {
            Ok(placed) => log::info!(
                "pharos: grid place restored tile={at} top={top:.0} placed={placed} path={}",
                current_path()
            ),
            Err(e) => log::warn!("pharos: grid place restored tile={at} placed=false error={e}"),
        }
    });
    true
}

/// The page's query, `?` and all, as `location.search` reads: the app's
/// history keeps whole addresses, a library's filter with them (B1276).
pub fn current_search() -> String {
    tv_page::search_of(&current_address()).to_owned()
}

/// A listener for the grid's place settling, removed on drop.
pub struct ScrollWatch(u64);

impl Drop for ScrollWatch {
    fn drop(&mut self) {
        unlisten(self.0);
    }
}

/// Call `on_settled` each time the bridge reports where the browse grid
/// stands, after its scroll or focus settles (FR-603).
pub fn on_scroll_settled(on_settled: impl FnMut() + 'static) -> ScrollWatch {
    ScrollWatch(listen(Listener::Settled(Box::new(on_settled))))
}

/// The TV keeps only a browse grid's rows near the screen in the page
/// (B1406): a whole library's tiles and posters cost the Shield a second
/// to mount and over 100 MB.
pub const WINDOWED_GRID: bool = true;

/// A listener for the browse grid's geometry, removed on drop.
pub struct GridViewWatch(u64);

impl Drop for GridViewWatch {
    fn drop(&mut self) {
        unlisten(self.0);
    }
}

/// Call `on_view` each time the bridge reports where the browse grid on the
/// page shown stands, as it scrolls (B1406).
pub fn on_grid_view(on_view: impl FnMut(super::grid_window::GridView) + 'static) -> GridViewWatch {
    GridViewWatch(listen(Listener::Grid(Box::new(on_view))))
}

/// The last placement asked of the grid; geometry measured after the page
/// carried it out reports it or a later one.
static GRID_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn grid_seq() -> u64 {
    GRID_SEQ.load(Ordering::Relaxed)
}

fn next_grid_seq() -> u64 {
    GRID_SEQ.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
}

/// Asks the page where the browse grid stands now.
pub fn measure_grid() {
    run(tv_page::MEASURE_GRID_JS.to_owned());
}

/// Scrolls the panel `id` so its child `at` sits in the middle (the lyrics'
/// sung line, B1033). The page answers later: true means asked, not done.
pub fn center_child(id: &str, at: u32) -> bool {
    run(tv_page::center_child_js(id, at));
    true
}

pub fn reveal(_list: &str, _id: &str) {}

/// As the browser's: the row around `selector` scrolls sideways so the
/// element is in sight, and the page stays put.
/// `r` leaves the TV focus ring's 12px of room inside the row's edge (B1312).
pub fn reveal_across(selector: &str) {
    run(format!(
        "(() => {{ const el = document.querySelector({}); const row = el && el.parentElement; if (!row) return; \
         const o = row.getBoundingClientRect(), i = el.getBoundingClientRect(), r = 12; \
         if (i.left - r < o.left) row.scrollLeft += i.left - r - o.left; \
         else if (i.right + r > o.right) row.scrollLeft += i.right + r - o.right; }})();",
        js_str(selector)
    ));
}

pub struct PageHide;

pub fn on_page_hide(_on_hide: impl FnMut() + 'static) -> PageHide {
    PageHide
}

/// The episode turn (V790), run by the page's `window.pharosTurn` (B1412,
/// V1382): the `<video>` and the DOM are in the WebView, not here.
fn turn_call(call: tv_turn::Call<'_>) {
    run(tv_turn::call_js(call));
}

/// Asks the page to turn from the episode on screen. The page decides
/// whether it has a frame to turn away, so this never knows: `false`.
pub fn turn_begin(item: &str, dir: super::turn::Direction) -> bool {
    turn_call(tv_turn::Call::Begin(item, dir));
    false
}
pub fn turn_expect(item: &str, dir: super::turn::Direction) {
    turn_call(tv_turn::Call::Expect(item, dir));
}
pub fn turn_open(item: &str) {
    turn_call(tv_turn::Call::Open(item));
}
pub fn turn_ready(item: &str, image: Option<&str>, title: &str) {
    turn_call(tv_turn::Call::Ready { item, image, title });
}
pub fn turn_cancel(item: &str, reason: &str) {
    turn_call(tv_turn::Call::Cancel(item, reason));
}

/// A listener for the page going hidden, removed on drop.
pub struct PageLifecycle(u64);

impl Drop for PageLifecycle {
    fn drop(&mut self) {
        unlisten(self.0);
    }
}

/// Call `on_hidden` when the app leaves the screen, which hides the
/// WebView's page (FR-605); the bridge pauses a playing video first. The
/// WebView has no back/forward cache, so `on_restored` never runs.
pub fn on_page_lifecycle(
    on_hidden: impl FnMut() + 'static,
    _on_restored: impl FnMut() + 'static,
) -> PageLifecycle {
    PageLifecycle(listen(Listener::Hidden(Box::new(on_hidden))))
}

/// The Rust engine (spec 031) runs in the page as its own wasm module;
/// hls.js plays the rest of the HLS streams. Video never direct-plays
/// (`tv_page::NO_DIRECT_PLAY`), but a song's stream is a plain file, so a
/// direct stream plays from the server with the media token (B1029, V988).
pub async fn engine(kind: Engine) -> Result<Box<dyn PlaybackEngine>, String> {
    match kind {
        Engine::Direct => {
            // `DirectMedia` implements `Drop`, so struct-update syntax
            // cannot move the rest out of a default value (E0509).
            let mut engine = DirectMedia::default();
            engine.token = wait_for_media_token().await?;
            Ok(Box::new(engine))
        }
        Engine::RustHls => {
            load_engine().await?;
            Ok(Box::new(PageEngine::default()))
        }
        Engine::HlsJs | Engine::NativeHls => {
            load_hlsjs().await?;
            Ok(Box::new(HlsJs::default()))
        }
        Engine::Unsupported => Err("this TV cannot play HLS".into()),
    }
}

/// The Rust HLS engine's module: this crate's `pharos-tv-hls` bin, built to
/// wasm with its wasm-bindgen glue by `scripts/tv-hls.sh`.
const ENGINE_JS: &str = include_str!("../../assets/generated/tv-hls.js");
const ENGINE_WASM_B64: &str = include_str!("../../assets/generated/tv-hls.wasm.b64");

/// Load the engine's module into the page once; concurrent callers share the
/// one load.
async fn load_engine() -> Result<(), String> {
    let script = tv_page::engine_load_js(ENGINE_JS, ENGINE_WASM_B64.trim());
    let at = now_ms();
    let loaded = match page_eval(&script).join::<bool>().await {
        Ok(true) => Ok(()),
        Ok(false) => Err("the engine module loaded nothing".to_owned()),
        Err(e) => Err(format!("engine module: {e}")),
    };
    match &loaded {
        Ok(()) => log::info!(
            "pharos: playback engine=rust module outcome=loaded wasm_b64_bytes={} took_ms={:.0}",
            ENGINE_WASM_B64.len(),
            now_ms() - at
        ),
        Err(e) => log::warn!(
            "pharos: playback engine=rust module outcome=failed took_ms={:.0} error={e}",
            now_ms() - at
        ),
    }
    loaded
}

/// The Rust HLS engine playing in the page (`hls_page`). Its failures and
/// segment loads come back through the bridge, as do its log lines and client
/// events, which the bridge itself passes on. Dropping it ends the play.
#[derive(Default)]
struct PageEngine {
    video_id: String,
    listener: Option<u64>,
    /// Which attach started the page's play, so a late stop cannot end the
    /// one a later attach started on the same element.
    generation: u64,
}

impl PageEngine {
    fn stop(&mut self) {
        if let Some(listener) = self.listener.take() {
            unlisten(listener);
        }
        if !self.video_id.is_empty() {
            run(tv_page::engine_stop_js(&self.video_id, self.generation));
        }
    }
}

impl Drop for PageEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

impl PlaybackEngine for PageEngine {
    fn attach(
        &mut self,
        video_id: &str,
        url: &str,
        start_ms: u64,
        on_fatal: super::playback::OnFatal,
        on_fragment: super::playback::OnFragment,
    ) -> Result<(), String> {
        self.stop();
        let log_url = url.split('?').next().unwrap_or_default().to_owned();
        let on_event = move |event: tv_page::EngineEvent| match event {
            tv_page::EngineEvent::Started { error } if error.is_empty() => {
                log::info!("pharos: playback engine=rust page outcome=started url={log_url}");
            }
            tv_page::EngineEvent::Started { error } => {
                log::warn!(
                    "pharos: playback engine=rust page outcome=failed error={error} url={log_url}"
                );
                turn_call(tv_turn::Call::CancelCurrent("engine-fatal"));
                on_fatal(Fatal::of(
                    FailureKind::Unplayable,
                    format!("the player could not start ({error})"),
                ));
            }
            tv_page::EngineEvent::Fatal { kind, reason } => {
                // The stream is in trouble: show the player's own state,
                // not the turn, as the browser does.
                turn_call(tv_turn::Call::CancelCurrent("engine-fatal"));
                on_fatal(Fatal::of(FailureKind::from_label(&kind), reason));
            }
            tv_page::EngineEvent::Frag {
                bytes,
                load_ms,
                media_ms,
            } => on_fragment(super::playback::FragmentEvent::Loaded(
                super::playback::FragmentLoad {
                    bytes,
                    load_ms,
                    media_ms,
                },
            )),
            tv_page::EngineEvent::FragFailed { timed_out: true } => {
                on_fragment(super::playback::FragmentEvent::TimedOut);
            }
            tv_page::EngineEvent::FragFailed { timed_out: false } => {
                on_fragment(super::playback::FragmentEvent::Failed);
            }
            // The bridge passes these on itself, whichever play sent them.
            tv_page::EngineEvent::Line { .. } | tv_page::EngineEvent::Event { .. } => {}
        };
        let id = video_id.to_owned();
        self.generation = NEXT_HLS.fetch_add(1, Ordering::Relaxed);
        self.listener = Some(listen(Listener::Engine(
            id.clone(),
            self.generation,
            Box::new(on_event),
        )));
        self.video_id = id.clone();
        // The previous source's state must not answer for this one:
        // `video_metadata` would resolve on its `ready` at once.
        lock(&MEDIA).remove(&id);
        let token = android::token();
        run(tv_page::engine_start_js(&tv_page::EngineStart {
            video_id: &id,
            generation: self.generation,
            url: &hls_source(url),
            start_ms,
            device: super::app::this_device().label(),
            token: token.as_deref(),
        }));
        Ok(())
    }
}

/// hls.js, shipped inside the app. Fetched through the proxy it waited on
/// the server's first answer, and on a slow one (over `PROXY_DEADLINE`) the
/// player was left with no engine and no video.
const HLSJS: &str = include_str!("../../assets/vendor/hls.min.js");

/// Run the bundled hls.js in the page once.
async fn load_hlsjs() -> Result<(), String> {
    let script = format!(
        "if (window.Hls) return true; \
         const s = document.createElement('script'); \
         s.textContent = {}; \
         document.head.append(s); \
         return !!window.Hls;",
        js_str(HLSJS)
    );
    let loaded = match page_eval(&script).join::<bool>().await {
        Ok(true) => Ok(()),
        Ok(false) => Err("hls.js ran but defined no Hls".into()),
        Err(e) => Err(format!("hls.js: {e}")),
    };
    if let Err(e) = &loaded {
        log::warn!("pharos: hls.js load failed error={e}");
    }
    loaded
}

/// An hls.js player in the page, at `window.__pharosHls[id]`. Its errors and
/// fragment loads come back through the bridge; the recovery is chosen here,
/// as on the web. Dropping it destroys the player.
#[derive(Default)]
struct HlsJs {
    video_id: String,
    listener: Option<u64>,
    /// Which attach made the page's player, so a late `Drop` eval cannot
    /// destroy the one a later attach put at the same id.
    generation: u64,
    /// The play's start, seeks, stalls and summaries (V1337); ended once,
    /// when the play fails, is replaced or dropped.
    trace: Option<Rc<RefCell<PlayTrace>>>,
    media_listener: Option<u64>,
}

impl HlsJs {
    /// Ends the current play's trace and stops listening to its element.
    fn end_trace(&mut self, flush: Flush) {
        if let Some(listener) = self.media_listener.take() {
            unlisten(listener);
        }
        if let Some(trace) = self.trace.take() {
            let reports = trace.borrow_mut().finish(flush, trace_now());
            emit_trace(reports);
        }
    }
}

/// Sends what a play's trace reports: the log line, then the client event.
fn emit_trace(reports: Vec<Report>) {
    for report in reports {
        if report.is_warn() {
            warn(&report.line(ENGINE_HLSJS));
        } else {
            info(&report.line(ENGINE_HLSJS));
        }
        report_event(report.event(current_path(), ENGINE_HLSJS));
    }
}

/// The trace's clock: ms since the app started.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn trace_now() -> u64 {
    now_ms().max(0.0) as u64
}

/// Attach generations, shared by hls.js and direct players.
static NEXT_HLS: AtomicU64 = AtomicU64::new(1);

impl PlaybackEngine for HlsJs {
    fn attach(
        &mut self,
        video_id: &str,
        url: &str,
        start_ms: u64,
        on_fatal: super::playback::OnFatal,
        on_fragment: super::playback::OnFragment,
    ) -> Result<(), String> {
        let id = video_id.to_owned();
        let budget = RefCell::new(super::playback::RecoveryBudget::new());
        let log_url = url.split('?').next().unwrap_or_default().to_owned();
        // A re-attach ends the old play's trace before the new one starts.
        self.end_trace(Flush::Closed);
        let trace = Rc::new(RefCell::new(PlayTrace::new(trace_now(), start_ms)));
        let on_event = {
            let id = id.clone();
            let trace = Rc::clone(&trace);
            move |event: tv_page::HlsEvent| match event {
                tv_page::HlsEvent::Frag {
                    bytes,
                    load_ms,
                    media_ms,
                    track,
                    ..
                } => {
                    if track == tv_page::FragTrack::Audio {
                        return;
                    }
                    {
                        let mut budget = budget.borrow_mut();
                        budget.fragment_loaded();
                        // Loads keep coming while playing: each one checks
                        // whether the play head has passed the last rebuild.
                        budget.play_head(position_ms(&id));
                    }
                    // Every load ends a failure, even a cache hit with no
                    // timing; the watch decides what counts as a sample.
                    on_fragment(super::playback::FragmentEvent::Loaded(
                        super::playback::FragmentLoad {
                            bytes,
                            load_ms,
                            media_ms,
                        },
                    ));
                }
                tv_page::HlsEvent::Buffered {
                    bytes,
                    load_ms,
                    sn,
                    ttfb_ms,
                    track,
                } => {
                    let appended = tv_page::appended_of(sn, bytes, ttfb_ms, load_ms, track);
                    let summary = trace.borrow_mut().appended(appended, trace_now());
                    emit_trace(summary.into_iter().collect());
                }
                tv_page::HlsEvent::Error {
                    kind,
                    details,
                    fatal: false,
                    status,
                } if super::playback::hls_refusal(&kind, status, false).is_none() => {
                    if let Some(event) = super::playback::fragment_load_event(&kind, &details) {
                        on_fragment(event);
                    }
                    log::warn!(
                        "pharos: playback error engine=hlsjs type={kind} details={details} status={status} fatal=false url={log_url}"
                    );
                }
                tv_page::HlsEvent::Error {
                    kind,
                    details,
                    fatal,
                    status,
                } => {
                    // The stream is in trouble: show the player's own state,
                    // not the turn, as the browser does.
                    turn_call(tv_turn::Call::CancelCurrent("engine-fatal"));
                    if let Some(event) = super::playback::fragment_load_event(&kind, &details) {
                        on_fragment(event);
                    }
                    let mut budget = budget.borrow_mut();
                    budget.play_head(position_ms(&id));
                    let action = super::playback::hls_refusal(&kind, status, fatal)
                        .unwrap_or_else(|| budget.on_fatal(&kind, &details));
                    log::warn!(
                        "pharos: playback error engine=hlsjs type={kind} details={details} status={status} fatal={fatal} action={} attempt={} url={log_url}",
                        action.label(),
                        budget.attempts(&kind)
                    );
                    let p = format!("window.__pharosHls && window.__pharosHls[{}]", js_str(&id));
                    match action {
                        super::playback::Recovery::StartLoad => {
                            run(format!("const p = {p}; if (p) p.startLoad();"));
                        }
                        super::playback::Recovery::RecoverMedia => {
                            run(format!("const p = {p}; if (p) p.recoverMediaError();"));
                        }
                        super::playback::Recovery::Fail => {
                            let reports = trace.borrow_mut().finish(Flush::Fatal, trace_now());
                            emit_trace(reports);
                            // A refusal hls.js has not given up on yet stops here.
                            run(format!("const p = {p}; if (p) p.stopLoad();"));
                            on_fatal(Fatal::from_hls_answer(&kind, &details, status));
                        }
                    }
                }
            }
        };
        if let Some(old) = self.listener.take() {
            unlisten(old);
        }
        self.listener = Some(listen(Listener::Hls(id.clone(), Box::new(on_event))));
        let on_media = {
            let trace = Rc::clone(&trace);
            move |media: &tv_page::Media| {
                let Some(signal) = tv_page::signal_of(&media.ev, media.tick) else {
                    return;
                };
                let clip = tv_page::clip_of(media, trace_now());
                let reports = trace.borrow_mut().observe(signal, &clip);
                emit_trace(reports);
            }
        };
        self.media_listener = Some(listen(Listener::Media(id.clone(), Box::new(on_media))));
        self.trace = Some(trace);
        self.video_id = id.clone();
        self.generation = NEXT_HLS.fetch_add(1, Ordering::Relaxed);
        // The previous source's state must not answer for this one:
        // `video_metadata` would resolve on its `ready` at once.
        lock(&MEDIA).remove(&id);
        let start = super::playback::hls_start_position(start_ms);
        run(format!(
            r#"
const id = {id};
const v = document.getElementById(id);
if (!v) throw new Error("no <video id=" + id + ">");
window.__pharosHls = window.__pharosHls || {{}};
if (window.__pharosHls[id]) window.__pharosHls[id].destroy();
const token = {token};
// The G08 has 2.4 GB and swaps: keep 10 s behind the playhead (the
// default keeps all it can, ~70 s seen) and at most 60 s or 40 MB ahead.
const h = new Hls({{
  startPosition: {start},
  backBufferLength: 10,
  maxBufferLength: 30,
  maxMaxBufferLength: 60,
  maxBufferSize: 40 * 1000 * 1000,
  xhrSetup: {xhr_setup},
}});
h.__pharosGen = {generation};
window.__pharosHls[id] = h;
const send = (m) => window.__pharosSend && window.__pharosSend(Object.assign({{ t: "hls", id }}, m));
h.on(Hls.Events.ERROR, (_, d) => send({{ ev: "error", kind: String(d.type), details: String(d.details), fatal: !!d.fatal, status: (d.response && d.response.code) || 0 }}));
const fragStats = (ev, d) => {{
  if (!d.frag || (d.frag.type !== "main" && d.frag.type !== "audio")) return null;
  const st = d.frag.stats || d.stats || {{}};
  const l = st.loading || {{}};
  const from = l.first > 0 ? l.first : l.start;
  return {{ ev, track: d.frag.type, sn: typeof d.frag.sn === "number" ? d.frag.sn : 0,
         ttfb_ms: Math.max(0, Math.round((l.first || 0) - (l.start || 0))),
         bytes: Math.max(0, Math.round(st.loaded || 0)),
         load_ms: Math.max(0, Math.round((l.end || 0) - (from || 0))),
         media_ms: Math.max(0, Math.round((d.frag.duration || 0) * 1000)) }};
}};
h.on(Hls.Events.FRAG_LOADED, (_, d) => {{
  const m = fragStats("frag", d);
  if (m) send(m);
}});
h.on(Hls.Events.FRAG_BUFFERED, (_, d) => {{
  const m = fragStats("buffered", d);
  if (m) send(m);
}});
v.setAttribute({mark}, "hlsjs");
h.loadSource({url});
h.attachMedia(v);
"#,
            id = js_str(&id),
            mark = js_str(super::resume::ENGINE_MARK),
            url = js_str(&hls_source(url)),
            token = android::token().map_or_else(|| "null".to_owned(), |t| js_str(&t)),
            generation = self.generation,
            xhr_setup = super::playback::HLS_XHR_SETUP,
        ));
        Ok(())
    }
}

/// The Media-scoped token (ADR-0058) a directly played element's `src`
/// carries, kept fresh by [`keep_media_token`] for the open session.
static MEDIA_TOKEN: Mutex<Option<String>> = Mutex::new(None);

/// Which `open` the running [`keep_media_token`] loop belongs to: a reconnect
/// starts a new loop, and the old one, whose session is gone, stops.
static MEDIA_TOKEN_SESSION: AtomicU64 = AtomicU64::new(0);

/// Ask `api` for a media token now and again before each one expires (B1029, V988).
async fn keep_media_token(api: NativeApi) {
    let session = MEDIA_TOKEN_SESSION.fetch_add(1, Ordering::AcqRel) + 1;
    let call = CallInfo::default();
    while MEDIA_TOKEN_SESSION.load(Ordering::Acquire) == session {
        let wait_ms = match api.media_token(&call).await {
            Ok(t) => {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let now = wall_clock_ms() as u64;
                let wait = tv_page::media_token_wait_ms(t.expires_at_ms, now);
                log::info!(
                    "pharos: media token outcome=ok expires_in_s={} refresh_in_s={}",
                    t.expires_at_ms.saturating_sub(now) / 1000,
                    wait / 1000
                );
                *lock(&MEDIA_TOKEN) = Some(t.token);
                wait
            }
            Err(e) => {
                log::warn!(
                    "pharos: media token outcome=failed error={e} retry_in_s={}",
                    tv_page::MEDIA_TOKEN_MIN_WAIT_MS / 1000
                );
                tv_page::MEDIA_TOKEN_MIN_WAIT_MS
            }
        };
        // Slept in steps, so a loop a reconnect replaced stops within one.
        let mut left = wait_ms;
        while left > 0 && MEDIA_TOKEN_SESSION.load(Ordering::Acquire) == session {
            let step = left.min(tv_page::MEDIA_TOKEN_MIN_WAIT_MS);
            #[allow(clippy::cast_possible_truncation)]
            sleep_ms(step as u32).await;
            left -= step;
        }
    }
}

/// How long a direct play waits for the first media token after sign-in.
const MEDIA_TOKEN_WAIT_MS: u32 = 5_000;
const MEDIA_TOKEN_POLL_MS: u32 = 100;

/// The current media token, waiting up to [`MEDIA_TOKEN_WAIT_MS`] for the
/// first one.
async fn wait_for_media_token() -> Result<String, String> {
    let mut waited = 0;
    loop {
        if let Some(token) = lock(&MEDIA_TOKEN).clone() {
            return Ok(token);
        }
        if waited >= MEDIA_TOKEN_WAIT_MS {
            log::warn!(
                "pharos: engine picked=direct outcome=failed reason=no_media_token waited_ms={waited}"
            );
            return Err("the server gave this TV no media token to play with".into());
        }
        sleep_ms(MEDIA_TOKEN_POLL_MS).await;
        waited += MEDIA_TOKEN_POLL_MS;
    }
}

/// A song (or any direct stream) on its media element, loaded straight from
/// the server with the media token in its `src` (B1029, V988): the element
/// cannot send the device token, and through the page proxy it could not
/// seek. The element's own `error` comes back through the bridge.
#[derive(Default)]
struct DirectMedia {
    token: String,
    media_id: String,
    listener: Option<u64>,
    /// Which attach set the element's `src`, so a late `Drop` cannot clear
    /// the song a later attach put on the same element.
    generation: u64,
}

impl PlaybackEngine for DirectMedia {
    fn attach(
        &mut self,
        media_id: &str,
        url: &str,
        start_ms: u64,
        on_fatal: super::playback::OnFatal,
        _on_fragment: super::playback::OnFragment,
    ) -> Result<(), String> {
        let id = media_id.to_owned();
        let log_url = url.split('?').next().unwrap_or_default().to_owned();
        let on_error = {
            let log_url = log_url.clone();
            move |code: u16, message: String| {
                log::warn!(
                    "pharos: playback error engine=direct code={code} message={message} action=fail url={log_url}"
                );
                let reason = format!("the TV could not play this stream (code {code}) {message}");
                // MEDIA_ERR_DECODE: the bytes arrived and would not decode.
                // MEDIA_ERR_SRC_NOT_SUPPORTED: this WebView cannot play it.
                on_fatal(match code {
                    3 => Fatal::media(reason),
                    4 => Fatal::of(FailureKind::Unplayable, reason),
                    _ => Fatal::other(reason),
                });
            }
        };
        if let Some(old) = self.listener.take() {
            unlisten(old);
        }
        self.listener = Some(listen(Listener::MediaError(id.clone(), Box::new(on_error))));
        self.media_id = id.clone();
        self.generation = NEXT_HLS.fetch_add(1, Ordering::Relaxed);
        lock(&MEDIA).remove(&id);
        log::info!(
            "pharos: playback attach engine=direct id={id} start_ms={start_ms} url={log_url}"
        );
        #[allow(clippy::cast_precision_loss)]
        let start_s = start_ms as f64 / 1000.0;
        run(format!(
            r#"
const id = {id};
const v = document.getElementById(id);
if (!v) throw new Error("no media element id=" + id);
if (v.__pharosOnError) v.removeEventListener("error", v.__pharosOnError);
v.__pharosOnError = () => {{
  if (!v.getAttribute("src")) return;
  const e = v.error;
  window.__pharosSend && window.__pharosSend({{ t: "mediaerror", id,
    code: e ? e.code : 0, message: e ? String(e.message || "") : "" }});
}};
v.addEventListener("error", v.__pharosOnError);
const start = {start_s};
if (start > 0) v.addEventListener("loadedmetadata", () => {{ v.currentTime = start; }}, {{ once: true }});
v.setAttribute({mark}, "direct");
v.__pharosGen = {generation};
// Fetched with CORS (the server allows any origin), so the page's
// visualiser can analyse the sound (B1032).
v.crossOrigin = "anonymous";
v.src = {url};
"#,
            id = js_str(&id),
            mark = js_str(super::resume::ENGINE_MARK),
            url = js_str(&tv_page::direct_media_url(&server(), url, &self.token)),
            generation = self.generation,
        ));
        Ok(())
    }
}

impl Drop for DirectMedia {
    fn drop(&mut self) {
        if let Some(listener) = self.listener.take() {
            unlisten(listener);
        }
        if self.media_id.is_empty() {
            return;
        }
        run(format!(
            "const v = document.getElementById({}); \
             if (v && v.__pharosGen === {}) {{ \
             if (v.__pharosOnError) v.removeEventListener('error', v.__pharosOnError); \
             v.pause(); v.removeAttribute('src'); v.load(); }}",
            js_str(&self.media_id),
            self.generation
        ));
    }
}

/// The server's own address for a stream path. hls.js loads the playlists
/// and segments straight from the server, with the token in a header (the
/// server allows the app's origin): through the page proxy each segment
/// held a WebView request thread, a JNI copy of the body and the 8 s proxy
/// deadline.
/// The URL hls.js loads `url` from, logged with its reason: a downloaded
/// master through the page's own origin (the local handler answers it and
/// everything under it from disk), anything else from the server
/// (`direct_url`).
fn hls_source(url: &str) -> String {
    let local = super::offline_video::hls_local_source(super::ports::video_store().as_deref(), url);
    let log_url = url.split('?').next().unwrap_or_default();
    match local {
        Some(path) => {
            log::info!(
                "pharos: playback hls source verdict=local reason=stored_master url={log_url}"
            );
            path
        }
        None => {
            log::info!(
                "pharos: playback hls source verdict=direct reason=not_stored url={log_url}"
            );
            direct_url(&server(), url)
        }
    }
}

fn direct_url(base: &str, url: &str) -> String {
    if url.starts_with('/') {
        tv_page::server_url(base, url)
    } else {
        url.to_owned()
    }
}

impl Drop for HlsJs {
    fn drop(&mut self) {
        self.end_trace(Flush::Closed);
        if let Some(listener) = self.listener.take() {
            unlisten(listener);
        }
        if self.video_id.is_empty() {
            return;
        }
        run(format!(
            "const id = {}; const h = window.__pharosHls && window.__pharosHls[id]; \
             if (h && h.__pharosGen === {}) {{ h.destroy(); delete window.__pharosHls[id]; }}",
            js_str(&self.video_id),
            self.generation
        ));
        // MEDIA is left alone: a newer engine may already own this id, and
        // its attach cleared the entry for itself.
    }
}

pub fn warn(message: &str) {
    log::warn!("{message}");
}

pub fn info(message: &str) {
    log::info!("{message}");
}

pub use super::diagnostics::{forget_opt_in, load_opted_in, opted_in, set_opted_in};

/// Reads the user's opt-in, then sends the session's client events from
/// now on, and the held ones. An unreadable opt-in counts as off. As in the
/// browser, nothing leaves the TV unless the user opted in (FR-608).
pub fn install_telemetry(api: &NativeApi) {
    let api = api.clone();
    let begun = super::diagnostics::session();
    spawn_forever(async move {
        let opted = super::diagnostics::load_opted_in_since(&api, begun)
            .await
            .unwrap_or_else(|e| {
                log::warn!("pharos: diagnostics opt-in unreadable: {e}");
                false
            });
        let held = super::diagnostics::install(api.clone(), opted, begun);
        log::info!(
            "pharos: telemetry installed opted_in={opted} held={}",
            held.len()
        );
        if !held.is_empty() {
            send(api, held);
        }
    });
}

/// Submits one client event without waiting for it, if opted in. Opted out,
/// nothing is sent or held.
pub fn report_event(event: ClientEvent) {
    // Kept locally whatever the opt-in: it leaves only inside a pressed report.
    super::report::record_event(&event);
    if let Some((api, event)) = super::diagnostics::report(tv_page::tagged(event)) {
        send(api, vec![event]);
    }
}

fn send(api: NativeApi, events: Vec<ClientEvent>) {
    spawn_forever(async move {
        if let Some(e) = super::diagnostics::submit(&api, &events).await {
            log::warn!("pharos: client event submit failed: {e}");
        }
    });
}

/// `localStorage`'s twin: a file in the app's private directory.
pub fn stored_theme(key: &str) -> Result<Option<String>, String> {
    android::load_pref(key)
}

pub fn apply_tokens(declarations: &[(String, String)]) -> Result<(), String> {
    let style: String = declarations
        .iter()
        .map(|(name, value)| format!("{name}: {value}; "))
        .collect();
    set_root_attribute("style", style.trim_end());
    Ok(())
}

pub fn store_theme(key: &str, value: &str) -> Result<(), String> {
    android::store_pref(key, value)
}

/// The device token decides who is signed in at a cold start: no token (or
/// one that cannot be read) is nobody, whatever a preference says.
pub const TOKEN_DECIDES_SIGN_IN: bool = true;

/// The user id kept with the device token; `None` when there is no readable
/// token or none was stored with it.
pub fn token_user() -> Result<Option<String>, String> {
    android::load_token_user()
}

/// The user kept with the device token, only while that token is `seen`
/// (the one a new session was resumed with).
pub fn token_user_if(seen: &str) -> Result<Option<String>, String> {
    android::load_token_user_if(seen)
}

/// Drops the device token an ended session was opened with, only while it
/// is still the one on file (`token_file::forget_if`): a replacement a new
/// sign-in stored is kept. False when it was kept.
pub fn forget_token_if(seen: &str, user: Option<&str>) -> super::offline_video::TokenEnd {
    android::forget_refused_token(seen, user).into()
}

/// Keeps `user` with the device token, at sign-in, only while the token on
/// file is still `seen`, the one the request that named `user` was built
/// with. Err `token_changed` (a new sign-in's token landed in between: it
/// stays unpaired) or `no_token_seen`; either fails closed.
pub fn note_token_user(user: &str, seen: Option<&str>) -> Result<(), String> {
    android::pair_token_user(seen, user)
}

pub fn apply_subtitle_size(size: SubtitleSize) {
    set_root_attribute("data-subtitle-size", size.as_str());
}

pub fn apply_device(device: super::playback::DeviceClass) {
    set_root_attribute("data-device", device.label());
}

pub fn apply_library_transition(fx: LibraryTransition) {
    set_root_attribute("data-library-transition", fx.as_str());
}

pub fn apply_overlay_effect(fx: OverlayEffect) {
    set_root_attribute("data-overlay-fx", fx.as_str());
}

/// android: not yet read from the WebView. A TV is dark, wants no less
/// motion than it can draw, and has no fine pointer.
pub fn prefers(query: &str) -> bool {
    query.contains("prefers-color-scheme: dark")
}

pub struct MediaWatch;

pub fn on_media_change(_query: &str, _on_change: impl FnMut() + 'static) -> MediaWatch {
    MediaWatch
}

pub fn download(_filename: &str, _mime: &str, _text: &str) -> Result<(), crate::theme::ThemeError> {
    Ok(())
}

pub async fn pick_file(
    _accept: &str,
    _max_bytes: usize,
) -> Result<Option<String>, crate::theme::ThemeError> {
    Ok(None)
}

pub async fn pick_picture(_max_bytes: usize) -> Result<Option<Vec<u8>>, String> {
    Ok(None)
}

/// No frames on the host: a render loop here waits forever.
pub async fn animation_frame() -> f64 {
    std::future::pending().await
}

pub fn user_activated() -> bool {
    false
}

pub fn theme_palette() -> crate::render::Palette {
    crate::render::Palette::default()
}

pub fn audio_tap(_media_id: &str) -> Result<Box<dyn super::visualiser::AudioTap>, String> {
    Err(NO_BROWSER.into())
}

/// The visualiser module: this crate's `pharos-tv-visualiser` bin, built to
/// wasm with its wasm-bindgen glue by `scripts/tv-visualiser.sh`.
const VISUALISER_JS: &str = include_str!("../../assets/generated/tv-visualiser.js");
const VISUALISER_WASM_B64: &str = include_str!("../../assets/generated/tv-visualiser.wasm.b64");

static NEXT_VISUALISER: AtomicU64 = AtomicU64::new(1);

/// The music visualiser for `style`, drawn by the page (B1032, V992): this
/// app's Rust runs outside the WebView, where the canvas and the sound are.
/// `on_fallback` hears why it cannot draw; dropping it stops it.
pub struct PageVisualiser {
    id: u64,
    listener: u64,
}

pub fn page_visualiser(
    style: &str,
    host: bool,
    on_fallback: impl FnMut(String) + 'static,
) -> PageVisualiser {
    let id = NEXT_VISUALISER.fetch_add(1, Ordering::Relaxed);
    let listener = listen(Listener::Visualiser(id, Box::new(on_fallback)));
    let style = style.to_owned();
    log::info!("pharos: visualiser page run={id} style={style} host={host} action=start");
    spawn_detached(async move {
        // A failed load is logged there; the start still runs, as the page
        // holds the truth and reports it (B1036, V996).
        let _ = load_visualiser().await;
        run(tv_page::visualiser_start_for_js(id, &style, host));
    });
    PageVisualiser { id, listener }
}

impl Drop for PageVisualiser {
    fn drop(&mut self) {
        unlisten(self.listener);
        log::info!("pharos: visualiser page run={} action=stop", self.id);
        run(tv_page::visualiser_stop_js(self.id));
    }
}

/// The host's visualiser analysis, pushed into the page while this lives
/// (ADR-0133). The host decodes only while it is asked to; dropping this
/// tells it to stop.
pub struct HostFrames {
    stop: Rc<std::cell::Cell<bool>>,
    port: Arc<dyn super::ports::NativeAudio>,
}

pub fn host_frames(port: Arc<dyn super::ports::NativeAudio>) -> HostFrames {
    port.visualiser_enable(true);
    log::info!("pharos: visualiser host frames action=start");
    let stop = Rc::new(std::cell::Cell::new(false));
    let (flag, source) = (stop.clone(), port.clone());
    spawn_detached(async move {
        let mut last_rate = None;
        while !flag.get() {
            let (send, wait) = tv_page::next_push(&mut last_rate, source.visualiser_frame());
            if let Some(frame) = send {
                run(tv_page::visualiser_frame_js(&frame));
            }
            sleep_ms(wait).await;
        }
    });
    HostFrames { stop, port }
}

impl Drop for HostFrames {
    fn drop(&mut self) {
        self.stop.set(true);
        self.port.visualiser_enable(false);
        log::info!("pharos: visualiser host frames action=stop");
    }
}

/// Load the visualiser module into the page once; concurrent callers share
/// the one load.
async fn load_visualiser() -> Result<(), String> {
    let script = tv_page::visualiser_load_js(VISUALISER_JS, VISUALISER_WASM_B64.trim());
    let at = now_ms();
    match page_eval(&script).join::<bool>().await {
        Ok(true) => {
            log::info!(
                "pharos: visualiser module outcome=loaded wasm_b64_bytes={} took_ms={:.0}",
                VISUALISER_WASM_B64.len(),
                now_ms() - at
            );
            Ok(())
        }
        Ok(false) => Err("the visualiser module loaded nothing".into()),
        Err(e) => {
            log::warn!("pharos: visualiser module outcome=failed error={e}");
            Err(format!("visualiser module: {e}"))
        }
    }
}

/// Only the page itself reads the host's pushed frames.
pub fn host_frame_fresh() -> bool {
    false
}

pub fn media_playing(id: &str) -> bool {
    media(id).is_some_and(|(m, _)| m.src && !m.paused)
}

pub fn resume_context(_id: &str) -> super::resume::ResumeContext {
    super::resume::ResumeContext::unavailable()
}

pub fn tap_peak(_id: &str) -> Option<f32> {
    None
}

pub fn tap_wake(_id: &str) -> super::resume::Wake {
    super::resume::Wake::None
}

pub fn wake_media_tap(_id: &str) {}

pub fn rest_tap(_id: &str) -> Option<String> {
    None
}

/// The session's [`super::group_rpc::Groups`], as this TV's member.
pub type Groups = super::group_rpc::Groups;

pub fn groups(api: &NativeApi) -> Groups {
    Groups::new(api, android::group_device())
}

// ---- the bridge ---------------------------------------------------------

// Process-wide, not thread-local: on Android, Dioxus runs tasks and event
// handlers on more than one thread (seen on the TV), so a thread-local
// seen from a handler is not the one the bridge wrote.
static PATHS: LazyLock<Mutex<Paths>> = LazyLock::new(|| Mutex::new(Paths::new()));
/// The CSS viewport; a TV's WebView is 960 x 540 (spike 0) until the
/// bridge says otherwise.
static VIEWPORT: Mutex<(f64, f64)> = Mutex::new((960.0, 540.0));
/// The width of each element that carries `tv_page::MEASURE_ATTR`, as the
/// page last reported it.
static WIDTHS: LazyLock<Mutex<HashMap<String, f64>>> = LazyLock::new(Mutex::default);
static SESSION: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Mutex::default);
/// A registered listener, called outside the registry's lock.
type SharedListener = Arc<Mutex<Owned<Listener>>>;
static LISTENERS: Mutex<Vec<(u64, SharedListener)>> = Mutex::new(Vec::new());
static NEXT_LISTENER: AtomicU64 = AtomicU64::new(0);
static BRIDGED: AtomicBool = AtomicBool::new(false);
/// Per page path, where the arrow keys last left the focus: a selector
/// and which match it was (B712's rule, as on the web).
static LEFT_AT: LazyLock<Mutex<HashMap<String, (String, u32)>>> = LazyLock::new(Mutex::default);
/// Where the browse grid last stood: its page path, the tile with the
/// focus (else the first in view) and that tile's top in CSS px (FR-603).
static GRID_PLACE: Mutex<Option<(String, u32, f64)>> = Mutex::new(None);
/// Each media element's last pushed state and when it came (`now_ms`).
static MEDIA: LazyLock<Mutex<HashMap<String, (tv_page::Media, f64)>>> =
    LazyLock::new(Mutex::default);
/// Where the focus was as the key being handled went down.
static KEY_AT: Mutex<tv_page::KeyContext> = Mutex::new(tv_page::KeyContext {
    prevented: false,
    player: false,
    in_player: false,
    on_button: false,
    field: false,
});
/// What `probe_capabilities` found.
static CAPS: Mutex<Option<Capabilities>> = Mutex::new(None);

/// A poisoned lock still holds usable state: a panicking handler leaves
/// these maps whole.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A listener's closure holds the UI's `Rc`s, so it is not `Send`. It is
/// only made, called and dropped from Dioxus's own tasks and handlers,
/// which Dioxus runs one at a time even when on different threads; the
/// mutex around it orders those calls.
struct Owned<T>(T);

// SAFETY: see `Owned`: never touched by two threads at once, since every
// access is under its mutex from code Dioxus runs one at a time.
unsafe impl<T> Send for Owned<T> {}

/// The controls the arrow keys move between: the web's, and the player's
/// track pickers too, which a remote has no other way to reach.
/// The D-pad's stops. Fields too (FR-606): a join code, a switch, a slider.
const KEY_TARGETS: &str = "a[href], button:not([disabled]), select:not([disabled]), \
     input:not([disabled]):not([type='hidden']), textarea:not([disabled]), \
     [tabindex]:not([tabindex='-1'])";

/// An app-wide key listener: key, ctrl, meta; true takes the key.
type AppKeys = Box<dyn FnMut(&str, bool, bool) -> bool>;

enum Listener {
    App(AppKeys),
    Mode(Box<dyn FnMut(&str) -> bool>),
    Escape(Box<dyn FnMut()>),
    Pop(Box<dyn FnMut(String)>),
    /// Asked first on Back; `true` keeps the page where it is.
    Back(Box<dyn FnMut() -> bool>),
    /// The remote's Back at the first page; true when it used the press.
    Root(Box<dyn FnMut() -> bool>),
    /// hls.js events for the player on one media element.
    Hls(String, Box<dyn FnMut(tv_page::HlsEvent)>),
    /// The page's Rust HLS engine's events for the play one attach started
    /// on one media element: its id and its generation.
    Engine(String, u64, Box<dyn FnMut(tv_page::EngineEvent)>),
    /// Every event of the media element `id`, as its state arrived.
    Media(String, Box<dyn FnMut(&tv_page::Media)>),
    /// A media element's `timeupdate`, with its id.
    Tick(Box<dyn FnMut(&str)>),
    /// A directly played media element's `error`, for the element `id`.
    MediaError(String, Box<dyn FnMut(u16, String)>),
    /// Page visualiser run `id` could not draw: the fallback's label.
    Visualiser(u64, Box<dyn FnMut(String)>),
    /// The page went hidden: the app left the screen.
    Hidden(Box<dyn FnMut()>),
    /// The browse grid's place settled (`GRID_PLACE`).
    Settled(Box<dyn FnMut()>),
    /// The browse grid's geometry, as it scrolls.
    Grid(Box<dyn FnMut(super::grid_window::GridView)>),
    /// The remote's next or previous key; true when a player took it.
    Skip(Box<dyn FnMut(super::watch_view::Skip, &'static str) -> bool>),
}

fn listen(listener: Listener) -> u64 {
    install_bridge();
    let id = NEXT_LISTENER
        .fetch_add(1, Ordering::Relaxed)
        .wrapping_add(1);
    lock(&LISTENERS).push((id, Arc::new(Mutex::new(Owned(listener)))));
    id
}

fn unlisten(id: u64) {
    lock(&LISTENERS).retain(|(at, _)| *at != id);
}

/// `value` as a JavaScript string literal.
fn js_str(value: &str) -> String {
    serde_json::Value::String(value.to_owned()).to_string()
}

thread_local! {
    static PAGE: RefCell<Option<Rc<dyn Document>>> = const { RefCell::new(None) };
}

/// The page's `Document`. Dioxus 0.8 provides it in the window's scope, below
/// the root that `spawn_forever` tasks run in, where `document::eval` finds
/// none and falls back to a no-op that fails with `EvalError::Finished`. The
/// first call from inside the window keeps it for the tasks.
fn page() -> Rc<dyn Document> {
    if let Some(found) = try_consume_context::<Rc<dyn Document>>() {
        PAGE.with(|kept| *kept.borrow_mut() = Some(Rc::clone(&found)));
        return found;
    }
    PAGE.with(|kept| kept.borrow().clone()).unwrap_or_else(|| {
        log::warn!("pharos: eval before the page's document was seen");
        document::document()
    })
}

fn page_eval(script: &str) -> Eval {
    page().eval(script.to_owned())
}

/// Run `script` in the page without waiting for it. The eval starts here, in
/// the caller's scope, so a call from a component reaches the page.
fn run(script: String) {
    let eval = page_eval(&script);
    spawn_detached(async move {
        if let Err(e) = eval.await {
            log::warn!("pharos: eval failed error={e}");
        }
    });
}

fn set_root_attribute(name: &str, value: &str) {
    run(format!(
        "document.documentElement.setAttribute({}, {});",
        js_str(name),
        js_str(value)
    ));
}

/// Keys, Back and the viewport into Rust. The arrows are kept from the
/// WebView's own spatial navigation, which would move the focus a second
/// time, and Space, which a player button would also take as a click; Enter
/// is left to it, so the focused control is clicked.
const BRIDGE_JS: &str = r#"
const send = (v) => dioxus.send(v);
// Dioxus's toast serves its dev server only. The WebView put the focus on
// it when the app came back to the front, out of every key area (B1556).
document.getElementById("__dx-toast")?.setAttribute("inert", "");
__BAR_KEYS__
__TILE_HOLD__
// Not a <select>: OK opens its list, and the arrows have to move off it.
// A field typed into; a checkbox, switch or slider is not (FR-606).
const notTyped = /^(checkbox|radio|range|button|submit|reset|color|file|image)$/;
const inText = (t) => !!t && (t.isContentEditable || t.tagName === "TEXTAREA" ||
  (t.tagName === "INPUT" && !notTyped.test(t.type)));
const isRange = (t) => !!t && t.tagName === "INPUT" && t.type === "range";
// Whether the focused field keeps an arrow for itself rather than let the
// D-pad leave it (FR-606): a slider keeps left and right; a text field
// keeps left and right until its caret is at that end, and a text area
// keeps up and down too.
const fieldKeeps = (t, key) => {
  if (isRange(t)) return key === "ArrowLeft" || key === "ArrowRight";
  if (!inText(t)) return false;
  if (key === "ArrowUp" || key === "ArrowDown") return t.tagName === "TEXTAREA";
  if (t.isContentEditable || t.selectionStart == null) return false;
  const n = (t.value || "").length;
  if (key === "ArrowLeft") return !(t.selectionStart === 0 && t.selectionEnd === 0);
  if (key === "ArrowRight") return !(t.selectionStart === n && t.selectionEnd === n);
  return false;
};
// A remote has no Space: OK toggles a checkbox or switch, as Space does.
addEventListener("keydown", (e) => {
  const t = e.target;
  if (e.key !== "Enter" || e.repeat || !t || t.tagName !== "INPUT" || !/^(checkbox|radio)$/.test(t.type)) return;
  e.preventDefault();
  t.click();
}, true);
// Space too: the player's mode key toggles play, and the WebView would
// click the focused button as well (it cannot wait for Rust's answer).
const takes = new Set(["ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight", " "]);
// OK that commits a remote scrub (B907) must not also click the focused
// button, on its first press or while it is held.
// A left or right in the player starts or moves a scrub before its class
// has rendered, so a press inside the settle window (900 ms) counts too.
// The keys the player binds to a 10 s seek (keymap.rs), each of which
// starts a scrub.
const seekKeys = new Set(["ArrowLeft", "ArrowRight", "h", "l"]);
let okCommits = false;
let lastSeekKey = -1e9;
addEventListener("keyup", (e) => { if (e.key === "Enter") okCommits = false; });
const players = '#pharos-player, .pharos-listen';
// A remote has no Space: OK with the focus on the player itself (or on
// nothing) and the media keys play and pause, as Space does. Swapped in
// the capture phase, before any handler hears the remote's key.
addEventListener("keydown", (e) => {
  if (e.repeat || !e.isTrusted) return;
  const player = document.querySelector(players);
  if (!player) return;
  const at = document.activeElement;
  const onSlider = !!(at && at.matches && at.matches('__REMOTE_SLIDERS__'));
  const onPlayer = !at || at === document.body || at === player || onSlider;
  const v = player.querySelector("video, audio");
  const paused = !v || v.paused;
  // Stop (FR-609): a song pauses; a video pauses and leaves the player, as
  // Back does.
  if (e.key === "MediaStop") {
    e.preventDefault();
    e.stopImmediatePropagation();
    if (v && !v.paused) v.pause();
    if (v instanceof HTMLVideoElement) history.back();
    send({ t: "stop", video: v instanceof HTMLVideoElement });
    return;
  }
  const scrubbing = !!document.querySelector(".pharos-seek.is-scrubbing");
  // OK on the picture presses Skip or Up Next while one shows (FR-604):
  // the button is what the viewer is looking at.
  if (e.key === "Enter" && onPlayer && !scrubbing) {
    const press = player.querySelector('__OK_PRESSES__');
    if (press && press.getClientRects().length > 0) {
      e.preventDefault();
      e.stopImmediatePropagation();
      press.click();
      send({ t: "okpress", target: press.className });
      return;
    }
  }
  const toggle = (e.key === "Enter" && onPlayer && !scrubbing) || e.key === "MediaPlayPause" ||
    (e.key === "MediaPlay" && paused) || (e.key === "MediaPause" && !paused);
  if (!toggle) return;
  e.preventDefault();
  e.stopImmediatePropagation();
  if (!onSlider) player.focus({ preventScroll: true });
  player.dispatchEvent(new KeyboardEvent("keydown", { key: " ", bubbles: true, cancelable: true }));
}, true);
// The remote in the video player and the full music screen: Up and Down
// move between the player itself and its controls (the remote has its own
// volume keys), and Left and Right move between controls once one has the
// focus; on the player itself and on the seek bar Left and Right seek. Taken here, before
// the player's handler hears them. Not the volume slider: it would keep
// Left and Right for itself, and the remote has volume keys.
// A control scrolled out of a panel is no stop, nor is a lyrics line: the
// panel follows the song, so a walk down its lines never left it.
const inPanels = (el, player, r) => {
  for (let p = el.parentElement; p && p !== player; p = p.parentElement) {
    // The TV settings sheet scrolls under the remote (B1338): its clipped
    // rows stay stops, and the focus scrolls them into view.
    if (getComputedStyle(p).overflowY === "visible" || p.matches(".pharos-control-menus")) continue;
    const b = p.getBoundingClientRect();
    if (r.bottom <= b.top + 0.5 || r.top >= b.bottom - 0.5) return false;
  }
  return true;
};
const controlsIn = (player) => [...player.querySelectorAll(
  "button:not([disabled]), select:not([disabled]), a[href], __REMOTE_SLIDERS__"
)].filter((el) => {
  const r = el.getBoundingClientRect();
  return r.width > 0 && r.height > 0 && !el.matches('__REMOTE_SKIPS__') && inPanels(el, player, r);
});
const nearest = (from, els, key) => {
  const f = from.getBoundingClientRect();
  const fx = f.left + f.width / 2, fy = f.top + f.height / 2;
  let best = null, score = Infinity;
  for (const el of els) {
    if (el === from) continue;
    const r = el.getBoundingClientRect();
    const cx = r.left + r.width / 2, cy = r.top + r.height / 2;
    const sameRow = r.top < f.bottom - 0.5 && r.bottom > f.top + 0.5;
    let s = null;
    if (key === "ArrowDown" && r.top >= f.bottom - 0.5) s = (r.top - f.bottom) * 4 + Math.abs(cx - fx);
    if (key === "ArrowUp" && r.bottom <= f.top + 0.5) s = (f.top - r.bottom) * 4 + Math.abs(cx - fx);
    if (key === "ArrowRight" && sameRow && r.left >= f.right - 0.5) s = r.left - f.right + Math.abs(cy - fy);
    if (key === "ArrowLeft" && sameRow && r.right <= f.left + 0.5) s = f.left - r.right + Math.abs(cy - fy);
    if (s !== null && s < score) { score = s; best = el; }
  }
  return best;
};
addEventListener("keydown", (e) => {
  if (!e.isTrusted || !e.key.startsWith("Arrow")) return;
  const player = document.querySelector('__REMOTE_PLAYERS__');
  const at = document.activeElement;
  if (!player || !at || !player.contains(at)) return;
  const vertical = e.key === "ArrowUp" || e.key === "ArrowDown";
  const onPicture = at === player;
  if (!vertical && (onPicture || at.matches('__REMOTE_SLIDERS__'))) return;
  e.preventDefault();
  e.stopPropagation();
  // Any key shows the controls; this one does nothing else.
  player.dispatchEvent(new KeyboardEvent("keydown", { key: "Unidentified", bubbles: true }));
  const els = controlsIn(player);
  let to = null;
  if (onPicture) {
    to = player.querySelector('__PLAYER_HOME__') || els[0] || null;
  } else {
    to = nearest(at, els, e.key);
    if (!to && e.key === "ArrowUp") to = player;
  }
  if (to) to.focus({ preventScroll: true });
  if (to && to !== player && to.closest(".pharos-control-menus")) to.scrollIntoView({ block: "nearest" });
}, true);
const bridgeKey = (e) => {
  // An arrow the focused field does not keep leaves it: it is no longer
  // a key "in the field", so the D-pad moves on (FR-606).
  const field = inText(e.target) || isRange(e.target);
  const text = field && (!e.key.startsWith("Arrow") || fieldKeeps(e.target, e.key));
  const prevented = e.defaultPrevented;
  if (!text && !e.ctrlKey && !e.metaKey && !document.querySelector('.pharos-invite') && seekKeys.has(e.key) && e.target.closest && e.target.closest('#pharos-player')) lastSeekKey = performance.now();
  if (e.key === "Enter" && !e.repeat) okCommits = !!document.querySelector(".pharos-seek.is-scrubbing") || performance.now() - lastSeekKey < 900;
  if (e.key === "Enter" && okCommits) e.preventDefault();
  // A held arrow repeats (the player's scrub speeds up on it): the WebView
  // must not move the focus on the repeats either. Rust hears the first.
  if (!text && takes.has(e.key)) e.preventDefault();
  if (e.repeat) return;
  const player = document.querySelector(players);
  const at = document.activeElement;
  send({
    t: "key", key: e.key, ctrl: e.ctrlKey, meta: e.metaKey, text, prevented,
    player: !!player, in_player: !!(player && at && player.contains(at)),
    on_button: !!(at && at.matches && at.matches("a[href], button")),
    field,
  });
};
addEventListener("keydown", bridgeKey);
__ARROWS_SKIP_VDOM__
// The WebView takes the remote's Back only while it has a page to go back
// to; at the first one Android leaves the app, over an open player too. A
// guard entry under the first page keeps one there, and Rust decides what
// Back at the first page does.
if (!window.__pharosGuard) {
  window.__pharosGuard = true;
  history.replaceState("pharos-guard", "", location.href);
  history.pushState("pharos", "", location.href);
}
// Where the browse grid stands, for coming back to it (FR-603): the tile
// with the focus, else the first in view, and how far below the top it
// sits, sent once the scroll or the focus has settled.
let placeTimer = 0;
const gridPlace = () => {
  clearTimeout(placeTimer);
  placeTimer = setTimeout(() => {
    const grid = document.querySelector('__GRID__');
    if (!grid) return;
    // Only some of the tiles are in the page (B1406): each says its place.
    const tiles = [...grid.querySelectorAll(":scope > [data-at]")];
    const at = document.activeElement;
    let i = at && grid.contains(at) ? tiles.findIndex((t) => t.contains(at)) : -1;
    if (i < 0) i = tiles.findIndex((t) => t.getBoundingClientRect().bottom > 0);
    if (i < 0) return;
    send({ t: "place", path: location.pathname + location.search, tile: +tiles[i].dataset.at,
      top: tiles[i].getBoundingClientRect().top });
  }, 150);
};
addEventListener("scroll", gridPlace, { passive: true });
addEventListener("focusin", gridPlace);
__GRID_VIEW__
__MEASURE__
__BACK_CLOSE__
addEventListener("popstate", (e) => {
  const closed = closeOverlay();
  if (e.state === "pharos-guard") {
    history.pushState("pharos", "", location.href);
    send(closed ? { t: "backclose", what: closed, restore: false } : { t: "root" });
    return;
  }
  if (closed) {
    send({ t: "backclose", what: closed, restore: true });
    return;
  }
  send({ t: "pop", path: location.pathname + location.search });
});
window.__pharosSend = send;
// Media events do not bubble, but a capturing listener on the document
// hears every media element's. `timeupdate` stops here: Dioxus would hold
// the page for each of its four a second, so Rust hears it as a tick: once
// a second for a video, four times for a song, whose karaoke wipe and line
// changes need them (B1030).
const ticked = {};
// The last `progress` sent for each element: download progress feeds only
// the seek bar's buffered range, so once a second is plenty (B1386). Keyed
// by element, not id: a replacement element with the same id starts fresh.
const progressed = new WeakMap();
// A `progress` held back by that limit, sent once the second is up so the
// last range of a download is never lost.
const trailing = new WeakMap();
// The element's buffered ranges in whole ms.
const rangesOf = (v) => {
  const out = [];
  for (let i = 0; i < v.buffered.length; i++) {
    out.push([Math.round(v.buffered.start(i) * 1000), Math.round(v.buffered.end(i) * 1000)]);
  }
  return out;
};
const media = (e) => {
  const v = e.target;
  if (!(v instanceof HTMLMediaElement) || !v.id) return;
  let tick = false;
  if (e.type === 'timeupdate') {
    e.stopPropagation();
    const now = performance.now();
    const every = v instanceof HTMLVideoElement ? __VIDEO_TICK_MS__ : __AUDIO_TICK_MS__;
    if (now - (ticked[v.id] || 0) < every) return;
    ticked[v.id] = now;
    tick = true;
  }
  if (e.type === 'progress') {
    // Never a Dioxus event, which would hold the WebView until Rust answers.
    e.stopPropagation();
    const wait = 1000 - (performance.now() - (progressed.get(v) || 0));
    if (wait > 0) {
      if (!trailing.get(v)) {
        trailing.set(v, setTimeout(() => {
          trailing.delete(v);
          // A replaced element must not overwrite its successor's state.
          if (v.isConnected) media({ type: 'progress', target: v, stopPropagation() {} });
        }, wait));
      }
      return;
    }
    progressed.set(v, performance.now());
  }
  // Media buffered ahead of the play head; a stall also names where it ends.
  const here = Math.round(v.currentTime * 1000);
  const ranges = rangesOf(v);
  const range = ranges.find((r) => r[0] <= here && here < r[1]);
  const q = v.getVideoPlaybackQuality ? v.getVideoPlaybackQuality() : null;
  // Only the video JASSUB draws over carries its counters.
  const j = window.__pharosJassub;
  const d = j && j._video === v ? j.debug : null;
  send({
    t: "media", id: v.id, tick, ev: e.type, ns: v.networkState,
    fwd: range ? range[1] - here : 0,
    buffered: e.type === 'waiting' ? ranges.map((r) => r[0] + "-" + r[1]).join(",") : "",
    pos: v.currentTime,
    dur: Number.isFinite(v.duration) ? v.duration : null,
    paused: v.paused, ended: v.ended, seeking: v.seeking, ready: v.readyState,
    rate: v.playbackRate, vol: v.volume, muted: v.muted,
    w: v.videoWidth || 0, h: v.videoHeight || 0, src: !!v.currentSrc,
    dropped: q ? q.droppedVideoFrames : 0, frames: q ? q.totalVideoFrames : 0,
    sub_skipped: d ? d.droppedFrames : null, sub_drawn: d ? d.presentedFrames : null,
  });
};
for (const name of ["timeupdate", "play", "playing", "pause", "waiting", "canplay",
  "loadedmetadata", "durationchange", "seeking", "seeked", "ended", "volumechange",
  "ratechange", "emptied", "progress"]) {
  document.addEventListener(name, media, true);
}
// Leaving the app (Home, another app, the TV's input switch) hides the
// page. A video pauses here, before Rust hears of it, so it never plays on
// behind the launcher (FR-605); a song plays on, as music does elsewhere.
document.addEventListener("visibilitychange", () => {
  const hidden = document.hidden;
  let paused = 0;
  if (hidden) {
    for (const v of document.querySelectorAll("video")) {
      if (!v.paused) { v.pause(); paused++; }
    }
  }
  send({ t: "visibility", hidden, paused });
});
const size = () => send({ t: "size", w: innerWidth, h: innerHeight });
addEventListener("resize", size);
size();
await new Promise(() => {});
"#;

/// Start the bridge once: the page's history starts on the app's first
/// page, and its keys and Back come into Rust from then on.
fn install_bridge() {
    if BRIDGED.swap(true, Ordering::AcqRel) {
        return;
    }
    let start = current_address();
    let page = page();
    spawn_forever(async move {
        let _ = page
            .eval(format!(
                "history.replaceState('pharos', '', {});",
                js_str(&start)
            ))
            .await;
        // The episode turn (B1412) is its own script, not part of the
        // bridge: the E2E harness rebuilds the bridge from constants alone.
        if let Err(e) = page.eval(tv_turn::turn_script()).await {
            log::warn!("pharos: turn script install failed error={e}");
        }
        let mut bridge = page.eval(tv_page::bridge_script(BRIDGE_JS));
        log::info!(
            "pharos: bridge installed video_tick_ms={} audio_tick_ms={}",
            tv_page::VIDEO_TICK_MS,
            tv_page::AUDIO_TICK_MS
        );
        loop {
            match bridge.recv::<serde_json::Value>().await {
                Ok(value) => match tv_page::parse_bridge(&value) {
                    Some(message) => on_bridge(message),
                    None => log::warn!("pharos: bridge message unknown value={value}"),
                },
                Err(e) => {
                    log::warn!("pharos: bridge ended error={e}");
                    BRIDGED.store(false, Ordering::Release);
                    return;
                }
            }
        }
    });
}

fn on_bridge(message: Bridge) {
    let listeners: Vec<_> = lock(&LISTENERS)
        .iter()
        .map(|(_, f)| Arc::clone(f))
        .collect();
    match message {
        Bridge::Key {
            key,
            ctrl,
            meta,
            text,
            at,
        } => {
            *lock(&KEY_AT) = at;
            if at.field && !text && key.starts_with("Arrow") {
                log::info!("pharos: keys: field left via={key} path={}", current_path());
            }
            let mut taken = false;
            if let Some(skip) = tv_page::track_skip(&key) {
                for f in &listeners {
                    if let Ok(mut f) = f.try_lock() {
                        if let Listener::Skip(f) = &mut f.0 {
                            taken |= f(skip, "remote");
                        }
                    }
                }
                log::info!(
                    "pharos: remote key key={key} skip={} taken={taken}",
                    skip.label()
                );
                return;
            }
            for f in &listeners {
                if let Ok(mut f) = f.try_lock() {
                    if let Listener::App(f) = &mut f.0 {
                        taken |= f(&key, ctrl, meta);
                    }
                }
            }
            if taken {
                return;
            }
            if !(text || ctrl || meta || at.prevented) {
                for f in &listeners {
                    if let Ok(mut f) = f.try_lock() {
                        if let Listener::Mode(f) = &mut f.0 {
                            taken |= f(&key);
                        }
                    }
                }
            }
            // As on the web, Escape reaches these from a text field too.
            if taken || at.prevented || key != "Escape" {
                return;
            }
            for f in &listeners {
                if let Ok(mut f) = f.try_lock() {
                    if let Listener::Escape(f) = &mut f.0 {
                        f();
                    }
                }
            }
        }
        Bridge::Root => {
            let mut used = false;
            for f in &listeners {
                if let Ok(mut f) = f.try_lock() {
                    if let Listener::Root(f) = &mut f.0 {
                        used |= f();
                    }
                }
            }
            if !used {
                leave_app();
            }
        }
        Bridge::Pop { path } => {
            let mut kept = false;
            for f in &listeners {
                if let Ok(mut f) = f.try_lock() {
                    if let Listener::Back(f) = &mut f.0 {
                        kept |= f();
                    }
                }
            }
            if kept {
                // The WebView has already gone back an entry: put the page
                // that took Back back on top, so the next Back leaves it.
                let here = current_address();
                log::info!("pharos: back taken by the page path={here} popped_to={path}");
                run(format!(
                    "history.pushState('pharos', '', {});",
                    js_str(&here)
                ));
                return;
            }
            lock(&PATHS).popped_to(&path);
            for f in &listeners {
                if let Ok(mut f) = f.try_lock() {
                    if let Listener::Pop(f) = &mut f.0 {
                        // Routing takes the path; the query stays on top of
                        // PATHS for the page to read (current_search).
                        f(super::route::split_query(&path).0.to_owned());
                    }
                }
            }
        }
        Bridge::Size { w, h } => *lock(&VIEWPORT) = (w, h),
        Bridge::Width { id, w } => {
            lock(&WIDTHS).insert(id, w);
        }
        Bridge::Place { path, tile, top } => {
            if path != current_path() {
                return;
            }
            log::debug!("pharos: grid place tile={tile} top={top:.0} path={path}");
            *lock(&GRID_PLACE) = Some((path, tile, top));
            for f in &listeners {
                if let Ok(mut f) = f.try_lock() {
                    if let Listener::Settled(f) = &mut f.0 {
                        f();
                    }
                }
            }
        }
        Bridge::Grid { path, view } => {
            // The bridge sends the query too: a sorted or filtered grid's.
            if path != current_address() {
                return;
            }
            for f in &listeners {
                if let Ok(mut f) = f.try_lock() {
                    if let Listener::Grid(f) = &mut f.0 {
                        f(view);
                    }
                }
            }
        }
        Bridge::BackClose { what, restore } => {
            let here = current_path();
            log::info!("pharos: back closed overlay what={what} path={here}");
            if restore {
                // The WebView went back an entry; the page stays.
                run(format!(
                    "history.pushState('pharos', '', {});",
                    js_str(&here)
                ));
            }
        }
        Bridge::OkPress { target } => {
            log::info!("pharos: remote ok pressed target={target}");
        }
        Bridge::Stop { video } => {
            log::info!(
                "pharos: remote key key=MediaStop video={video} path={}",
                current_path()
            );
        }
        Bridge::Visibility { hidden, paused } => {
            log::info!(
                "pharos: page visibility hidden={hidden} paused_videos={paused} path={}",
                current_path()
            );
            // The screen wake goes with the app: a phone playing music in
            // a pocket must not keep its screen lit (051 FR-206).
            screen_wake_visibility(hidden);
            if !hidden {
                return;
            }
            for f in &listeners {
                if let Ok(mut f) = f.try_lock() {
                    if let Listener::Hidden(f) = &mut f.0 {
                        f();
                    }
                }
            }
        }
        Bridge::StyledResize { run } => {
            log::debug!("pharos: styled subtitles run={run} canvas resized");
            lift_styled_subtitles();
        }
        Bridge::Media(media) => {
            let at = now_ms();
            for f in &listeners {
                if let Ok(mut f) = f.try_lock() {
                    if let Listener::Media(on, f) = &mut f.0 {
                        if *on == media.id {
                            f(&media);
                        }
                    }
                }
            }
            let (id, tick) = (media.id.clone(), media.tick);
            lock(&MEDIA).insert(id.clone(), (media, at));
            if tick {
                for f in &listeners {
                    if let Ok(mut f) = f.try_lock() {
                        if let Listener::Tick(f) = &mut f.0 {
                            f(&id);
                        }
                    }
                }
            }
        }
        Bridge::Hls { id, event } => {
            for f in &listeners {
                if let Ok(mut f) = f.try_lock() {
                    if let Listener::Hls(on, f) = &mut f.0 {
                        if *on == id {
                            f(event.clone());
                        }
                    }
                }
            }
        }
        Bridge::Engine { id, gen, event } => match event {
            tv_page::EngineEvent::Line { warn: true, text } => log::warn!("{text}"),
            tv_page::EngineEvent::Line { warn: false, text } => log::info!("{text}"),
            tv_page::EngineEvent::Event {
                kind,
                level,
                fields,
            } => match tv_page::engine_client_event(kind, level, &fields, current_path()) {
                Ok(event) => report_event(event),
                Err(unknown) => log::warn!(
                    "pharos: playback engine=rust client event dropped unknown={unknown}"
                ),
            },
            event => {
                let mut delivered = false;
                for f in &listeners {
                    if let Ok(mut f) = f.try_lock() {
                        if let Listener::Engine(on, attach, f) = &mut f.0 {
                            if *on == id && *attach == gen {
                                delivered = true;
                                f(event.clone());
                            }
                        }
                    }
                }
                if !delivered {
                    // An earlier play's late event, or one whose play has
                    // already stopped: it must not fail the play after it.
                    log::info!(
                        "pharos: playback engine=rust page event dropped id={id} gen={gen} event={}",
                        event.label()
                    );
                }
            }
        },
        Bridge::Visualiser { id, reason, error } => {
            // The page's own outcome for the run (B1036, V996): only a
            // fallback reaches the music screen.
            if matches!(reason.as_str(), "started" | "stopped_first") {
                log::info!("pharos: visualiser page run={id} outcome={reason}");
                return;
            }
            log::warn!(
                "pharos: visualiser page run={id} outcome=fallback reason={reason} error={error}"
            );
            for f in &listeners {
                if let Ok(mut f) = f.try_lock() {
                    if let Listener::Visualiser(on, f) = &mut f.0 {
                        if *on == id {
                            f(reason.clone());
                        }
                    }
                }
            }
        }
        Bridge::MediaError { id, code, message } => {
            for f in &listeners {
                if let Ok(mut f) = f.try_lock() {
                    if let Listener::MediaError(on, f) = &mut f.0 {
                        if *on == id {
                            f(code, message.clone());
                        }
                    }
                }
            }
        }
    }
}

/// The page's answer to a focus move's first eval.
#[derive(serde::Deserialize)]
struct Targets {
    /// The focused control's rect; `None` with the focus on nothing.
    from: Option<super::keymap::Rect>,
    /// The shown controls in the move's scope: rect, and whether it is in
    /// the docked player bar.
    targets: Vec<(super::keymap::Rect, bool)>,
    /// Whether the focus was on an element in no key area (B1556), which
    /// the move treats as the focus on nothing.
    #[serde(default)]
    stray: bool,
    /// Whether the focused control is in the docked player bar.
    #[serde(default)]
    from_docked: bool,
}

/// Collect the controls in the focused control's scope (an open modal
/// dialog, else its `data-keys` area; First and Last its `data-keys-list`),
/// or report the focus on nothing. `window.__pharosTargets` keeps them for
/// the focusing eval.
fn targets_js(first_or_last: bool) -> String {
    format!(
        r#"
const T = {targets};
const shown = (area) => [...area.querySelectorAll(T)].filter((el) => {{
  const r = el.getBoundingClientRect();
  return r.width > 0 && r.height > 0;
}});
{scope_js}
const active = document.activeElement && document.activeElement !== document.body ? document.activeElement : null;
const {{ scope, from, stray }} = keyFrom(active, {list});
const els = scope ? shown(scope) : [];
window.__pharosTargets = els;
const rect = (el) => {{ const r = el.getBoundingClientRect(); return [r.left, r.top, r.width, r.height]; }};
const docked = (el) => !!el.closest(".pharos-stage.is-mini");
return {{
  from: from ? rect(from) : null,
  stray,
  from_docked: !!from && docked(from),
  targets: els.map((el) => [rect(el), docked(el)]),
}};
"#,
        targets = js_str(KEY_TARGETS),
        list = first_or_last,
        scope_js = tv_page::KEY_SCOPE_JS,
    )
}

/// Focus the `at`th control the last `targets_js` found and return how to
/// find it again on this page: a selector and its nth match.
fn focus_js(at: usize) -> String {
    format!(
        r#"
const el = (window.__pharosTargets || [])[{at}];
if (!el) return ["", 0];
el.focus();
el.scrollIntoView(false);
const q = (v) => v.replace(/\\/g, "\\\\").replace(/'/g, "\\'");
const href = el.getAttribute("href");
const sel = href !== null ? `[href='${{q(href)}}']` : el.id ? `[id='${{q(el.id)}}']` : "";
return [sel, sel ? Math.max([...document.querySelectorAll(sel)].indexOf(el), 0) : 0];
"#
    )
}

/// With the focus on nothing: the control the keys left this page on, when
/// shown, unless a modal dialog is open; else the first control in view in
/// the modal, the page's content, or its key area.
fn arrive_js(left: Option<&(String, u32)>) -> String {
    let (sel, nth) = left.map_or(("", 0), |(s, n)| (s.as_str(), *n));
    format!(
        r#"
const T = {targets};
const visible = (el) => {{ const r = el.getBoundingClientRect(); return r.width > 0 && r.height > 0; }};
const go = (el) => {{ el.focus(); el.scrollIntoView(false); return true; }};
const modal = document.querySelector("[aria-modal='true']");
const sel = {sel};
if (!modal && sel) {{
  const el = document.querySelectorAll(sel)[{nth}];
  if (el && visible(el)) return go(el);
}}
const inView = (area) => area && [...area.querySelectorAll(T)].find((el) => {{
  const r = el.getBoundingClientRect();
  return r.width > 0 && r.height > 0 && r.top + r.height > 0 && r.top < innerHeight;
}});
const first = modal ? inView(modal) : (inView(document.querySelector("[data-keys] main")) || inView(document.querySelector("[data-keys]")));
return first ? go(first) : false;
"#,
        targets = js_str(KEY_TARGETS),
        sel = js_str(sel),
    )
}

async fn move_focus_now(dir: super::keymap::Dir) -> Result<(), String> {
    use super::keymap::Dir;
    let first_or_last = matches!(dir, Dir::First | Dir::Last);
    let found: Targets = page_eval(&targets_js(first_or_last))
        .join()
        .await
        .map_err(|e| e.to_string())?;
    let Some(from) = found.from else {
        let path = current_address();
        let left = lock(&LEFT_AT).get(&path).cloned();
        let arrived: bool = page_eval(&arrive_js(left.as_ref()))
            .join()
            .await
            .map_err(|e| e.to_string())?;
        tv_page::log_stray_arrival(found.stray, arrived, |line| log::info!("{line}"));
        return Ok(());
    };
    let controls = &found.targets;
    let Some(at) = super::keymap::pick_docked(dir, from, found.from_docked, controls) else {
        return Ok(());
    };
    if controls[at].0 == from {
        return Ok(());
    }
    if !found.from_docked && controls[at].1 && dir == Dir::Up {
        log::info!("pharos: keys: mini bar reached via=up_from_top");
    }
    // Only the control moved to is marked for coming back: marking every
    // one ran a document-wide query per control, hundreds on a home page.
    let (sel, nth): (String, u32) = page_eval(&focus_js(at))
        .join()
        .await
        .map_err(|e| e.to_string())?;
    if !sel.is_empty() {
        let path = current_address();
        let mut m = lock(&LEFT_AT);
        if m.len() >= 64 && !m.contains_key(&path) {
            m.clear();
        }
        m.insert(path, (sel, nth));
    }
    Ok(())
}

// ---- the server proxy ---------------------------------------------------

/// The request headers passed on to the server. Not `Range`: the Android
/// WebView cuts a ranged request's answer out of the whole body itself, so
/// the proxy fetches and answers whole.
const PASSED_ON: [&str; 2] = ["accept", "if-none-match"];
/// How long the proxy waits for the server before answering 503.
///
/// wry blocks the WebView's request thread on our answer for at most 10 s
/// and then panics (`recv_timeout(..).unwrap()` in wry's android module),
/// which wedges the app. A first transcoded segment, a resume point deep
/// into a title in particular, can take the server longer than that. A 503
/// instead is an ordinary load error that hls.js retries.
const PROXY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(8);
/// The most redirects one proxied request follows.
const PROXY_REDIRECTS: usize = 5;
/// The response headers passed back to the page.
const PASSED_BACK: [&str; 4] = ["content-type", "cache-control", "etag", "last-modified"];

/// The proxy's client, or why there is none: one that cannot be built is
/// never replaced by a default one (no TLS config, the default redirect
/// policy that would carry the token), so every proxied request is refused.
fn http() -> &'static Result<reqwest::Client, String> {
    static CLIENT: std::sync::OnceLock<Result<reqwest::Client, String>> =
        std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
        // reqwest 0.13's default verifier is rustls-platform-verifier, which
        // on Android needs JNI setup this app does not do. Use the shared
        // ring + webpki-roots config the server uses.
        // Redirects are followed by hand in `fetch_server`, hop by hop, so
        // the device token never rides one off its origin.
        let builder = reqwest::Client::builder()
            .user_agent(tv_page::USER_AGENT)
            .redirect(reqwest::redirect::Policy::none());
        let built = tv_page::proxy_client(|| {
            let tls = pharos_api::tls::client_config().map_err(|e| format!("tls config: {e}"))?;
            builder
                .tls_backend_preconfigured(tls)
                .build()
                .map_err(|e| e.to_string())
        });
        if let Err(why) = &built {
            log::error!("pharos: proxy refused reason={why}");
        }
        built
    })
}

/// The device token for a request to `url`, when it may go there
/// ([`tv_page::token_allowed`]). One withheld is logged with the reason,
/// at warn the first time and at debug after, since every request to a
/// plain-http server would repeat it.
fn token_for(url: &str, what: &str) -> Option<String> {
    allowed_token(url, what, android::token()?)
}

/// `token` for a request to `url`, when it may go there; logged as
/// [`token_for`] logs a withheld one.
fn allowed_token(url: &str, what: &str, token: String) -> Option<String> {
    match tv_page::token_allowed(url, tv_page::DEFAULT_SERVER) {
        Ok(()) => Some(token),
        Err(reason) => {
            static WARNED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                log::debug!("pharos: device token withheld for={what} reason={reason}");
            } else {
                log::warn!("pharos: device token withheld for={what} reason={reason}");
            }
            None
        }
    }
}

/// The phone's transport for [`tv_page::proxy_get`]: one reqwest GET, no
/// redirect followed (the client's policy is `none`).
impl tv_page::ProxyTransport for reqwest::Client {
    type Response = reqwest::Response;
    async fn get(
        &self,
        url: &str,
        headers: &[(String, String)],
    ) -> Result<reqwest::Response, String> {
        let mut req = reqwest::Client::get(self, url);
        for (name, value) in headers {
            req = req.header(name, value);
        }
        req.send()
            .await
            .map_err(|e| tv_page::error_chain(&e.without_url()))
    }
}

impl tv_page::ProxyResponse for reqwest::Response {
    fn status(&self) -> u16 {
        reqwest::Response::status(self).as_u16()
    }
    fn header(&self, name: &str) -> Option<String> {
        self.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    }
    fn redirect(&self) -> Option<Result<String, String>> {
        let target = tv_page::redirect_target(
            reqwest::Response::status(self).is_redirection(),
            self.headers()
                .get(reqwest::header::LOCATION)
                .map(|v| v.to_str().map_err(|_| ())),
            |location| {
                self.url()
                    .join(location)
                    .map(|u| u.to_string())
                    .map_err(|e| e.to_string())
            },
        );
        if let Some(Err(why)) = &target {
            log::warn!("download redirect verdict=refused reason=location_unusable error={why}");
        }
        target
    }
    async fn body(self) -> Result<Vec<u8>, String> {
        self.bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| tv_page::error_chain(&e.without_url()))
    }
}

/// GET `path_and_query` from the server with the device token in a header,
/// through [`tv_page::proxy_get`]. Returns the status, the passed-back
/// headers and the body.
async fn fetch_server(
    path_and_query: &str,
    headers: &[(String, String)],
) -> Result<(u16, Vec<(String, String)>, Vec<u8>), String> {
    let url = tv_page::server_url(&server(), path_and_query);
    let token = token_for(&url, "proxy");
    let log = |level: tv_page::Level, line: String| match level {
        tv_page::Level::Debug => log::debug!("{line}"),
        tv_page::Level::Info => log::info!("{line}"),
        tv_page::Level::Warn => log::warn!("{line}"),
    };
    tv_page::proxy_get(
        http(),
        tv_page::ProxyGet {
            url,
            token,
            headers,
            build_server: tv_page::DEFAULT_SERVER,
            passed_back: &PASSED_BACK,
            max_hops: PROXY_REDIRECTS,
        },
        &log,
    )
    .await
}

/// How long a download's request or one chunk of its body may go without
/// an answer before it counts as a failure (a retryable one: no signal).
const DOWNLOAD_STALL: std::time::Duration = std::time::Duration::from_secs(30);

/// The phone's video downloads over the same client, token and server
/// address as the proxy, the body streamed rather than held.
struct ServerFetcher;

/// The device token for a download run of `owner`'s
/// ([`token_file::run_token`](super::token_file::run_token)). Err names the
/// refusal; nothing is sent.
fn token_for_run(owner: &str) -> Result<String, String> {
    android::run_token(owner)
}

/// The client the downloads use. Its redirect policy follows a redirect
/// only to the same scheme, host and port as the request (the download
/// sends the device token): a cross-host redirect or an https-to-http
/// downgrade stops and is logged. A playlist followed to another key is
/// stored with its references rebased onto it ([`key_under_base`],
/// [`localize_playlist`](super::kept_video::localize_playlist)). Not
/// `https_only`: a plain-http server on the LAN must keep working. [`http`] is the proxy's and is unchanged.
fn download_http() -> &'static Result<reqwest::Client, String> {
    static CLIENT: std::sync::OnceLock<Result<reqwest::Client, String>> =
        std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let policy = reqwest::redirect::Policy::custom(|attempt| {
            let first = attempt
                .previous()
                .first()
                .map_or_else(String::new, |u| u.to_string());
            if tv_page::redirects_exceeded(attempt.previous().len()) {
                return attempt.error("too many redirects");
            }
            // Same origin only. A playlist may move: the store rebases its
            // references onto where it was answered from.
            match tv_page::redirect_verdict(&first, attempt.url().as_str()) {
                Ok(()) => attempt.follow(),
                Err(reason) => {
                    log::warn!(
                        "pharos: video download redirect stopped reason={reason} status={}",
                        attempt.status()
                    );
                    attempt.stop()
                }
            }
        });
        let built = tv_page::built_client(|| {
            let tls = pharos_api::tls::client_config().map_err(|e| format!("tls config: {e}"))?;
            reqwest::Client::builder()
                .user_agent(tv_page::USER_AGENT)
                .redirect(policy)
                .tls_backend_preconfigured(tls)
                .build()
                .map_err(|e| e.to_string())
        });
        if let Err(why) = &built {
            log::error!("pharos: video download refused reason={why}");
        }
        built
    })
}

/// A response, and the key it was answered from when a redirect moved it.
struct ServerBody(reqwest::Response, Option<String>);

fn no_answer(what: &str) -> FetchError {
    FetchError {
        status: None,
        message: format!("{what} timed out after {DOWNLOAD_STALL:?}"),
    }
}

impl Body for ServerBody {
    fn next_chunk(&mut self) -> BoxFut<'_, Result<Option<Vec<u8>>, FetchError>> {
        Box::pin(async move {
            match tokio::time::timeout(DOWNLOAD_STALL, self.0.chunk()).await {
                Err(_) => Err(no_answer("body")),
                Ok(Ok(chunk)) => Ok(chunk.map(|c| c.to_vec())),
                Ok(Err(e)) => Err(FetchError {
                    status: None,
                    message: format!("body {}", tv_page::error_chain(&e.without_url())),
                }),
            }
        })
    }

    fn final_key(&self) -> Option<String> {
        self.1.clone()
    }
}

impl Fetcher for ServerFetcher {
    fn check_owner(&self, owner: &str) -> Result<(), String> {
        token_for_run(owner).map(|_| ())
    }

    fn server_base(&self) -> String {
        server()
    }

    fn open<'a>(
        &'a self,
        owner: &'a str,
        key: &'a str,
    ) -> BoxFut<'a, Result<Box<dyn Body>, OpenFailed>> {
        Box::pin(async move {
            // Bound to the run's owner before anything is sent: another
            // user's token never goes out for this run, and a refusal sends
            // nothing at all (fail closed).
            let token = token_for_run(owner).map_err(OpenFailed::NotOwner)?;
            // No client, no download: never a default one without the
            // redirect policy.
            let client = download_http()
                .as_ref()
                .map_err(|why| OpenFailed::Refused(format!("no client: {why}")))?;
            let base = server();
            let url = tv_page::server_url(&base, key);
            let mut req = client.get(&url);
            if let Some(token) = allowed_token(&url, "video_download", token) {
                req = req.header("X-Emby-Token", token);
            }
            let resp = tokio::time::timeout(DOWNLOAD_STALL, req.send())
                .await
                .map_err(|_| no_answer("request"))?
                .map_err(|e| {
                    // Too many redirects answers the same on every try.
                    let redirect = e.is_redirect();
                    let chain = tv_page::error_chain(&e.without_url());
                    if redirect {
                        OpenFailed::Refused(format!("send {chain}"))
                    } else {
                        OpenFailed::Fetch(FetchError {
                            status: None,
                            message: format!("send {chain}"),
                        })
                    }
                })?;
            let status = resp.status();
            // Where a followed redirect left the request: a playlist's
            // references resolve against it, so the store rebases them.
            let moved = match landed(&base, &url, resp.url().as_str(), key) {
                Landed::Asked => None,
                Landed::Moved(final_key) => Some(final_key),
                Landed::OutsideBase => {
                    log::warn!(
                        "pharos: video download redirect refused reason=outside_base_path url_path={} final_path={}",
                        url_path(key),
                        url_path(resp.url().as_str())
                    );
                    return Err(OpenFailed::Refused(
                        "redirected outside the server's base path".to_owned(),
                    ));
                }
            };
            if status.is_success() {
                Ok(Box::new(ServerBody(resp, moved)) as Box<dyn Body>)
            } else {
                Err(OpenFailed::Fetch(FetchError {
                    status: Some(status.as_u16()),
                    message: String::new(),
                }))
            }
        })
    }
}

/// Opens the phone's store of downloaded video under `root`, restarts the
/// downloads a closed app left half done, and registers it as the app's
/// [`VideoStore`](super::kept_video::VideoStore). The downloads run on a
/// runtime of their own: one thread, because they wait on the network and
/// the disk, and RAM is scarce. Call once, before launch.
pub fn register_video_store(
    root: std::path::PathBuf,
    budget: Arc<dyn Budget>,
) -> Result<(), super::ports::RegisterFailed> {
    use super::ports::RegisterFailed;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| RegisterFailed::BeforeOpen(format!("video runtime: {e}")))?;
    let handle = runtime.handle().clone();
    std::thread::Builder::new()
        .name("pharos-video".into())
        .spawn(move || runtime.block_on(std::future::pending::<()>()))
        .map_err(|e| RegisterFailed::BeforeOpen(format!("video thread: {e}")))?;
    let store = DiskVideoStore::open(
        root,
        Env {
            fetcher: Arc::new(ServerFetcher),
            budget,
            sleep: Arc::new(|secs| {
                Box::pin(tokio::time::sleep(std::time::Duration::from_secs(secs)))
            }),
            now: iso_now,
            runtime: handle,
            remove_dir: |dir| std::fs::remove_dir_all(dir),
        },
    );
    super::ports::register_video_store(store).map_err(|e| RegisterFailed::AfterOpen(e.to_string()))
}

/// Logs where a stream request was answered from: playlists at info,
/// segments at debug, other requests not at all.
fn log_video_request(key: &str, verdict: Verdict, bytes: u64) {
    let line = request_line(key, verdict, bytes);
    match loudness(request_class(key)) {
        Some(Loudness::Info) => log::info!("{line}"),
        Some(Loudness::Debug) => log::debug!("{line}"),
        None => {}
    }
}

/// The stored file's bytes, read whole: the WebView's response is a buffer,
/// and a segment is a few MB at most. `None` when the file would not read
/// (logged; the network answers instead). Which file answers, and for whom,
/// is decided by `offline_video::offline_file_for`, off the device.
async fn read_stored(file: &StoredFile, key: &str) -> Option<Vec<u8>> {
    match tokio::fs::read(&file.path).await {
        Ok(body) => Some(body),
        Err(e) => {
            log::warn!(
                "pharos: video request class={} verdict=stored_unreadable url_path={} error={e}",
                request_class(key).label(),
                url_path(key)
            );
            None
        }
    }
}

/// Answer the page's requests to the server (`tv_page::proxied_segments`)
/// by fetching them with the token in a header. Call once, in the root
/// component.
pub fn use_server_proxy() {
    for segment in tv_page::proxied_segments() {
        dioxus::mobile::use_asset_handler(segment, move |request, responder| {
            let path = request.uri().path_and_query().map_or_else(
                || request.uri().path().to_owned(),
                |p| p.as_str().to_owned(),
            );
            let header = |name: &str| {
                request
                    .headers()
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned)
            };
            let headers: Vec<(String, String)> = PASSED_ON
                .iter()
                .filter_map(|name| header(name).map(|v| ((*name).to_owned(), v)))
                .collect();
            // Decided now, on the caller's thread: the signed-in user this
            // request belongs to (`None` after a sign-out) picks the stored
            // file, if any.
            let offline = super::offline_video::offline_file_for(
                super::ports::video_store().as_deref(),
                &path,
            );
            tokio::spawn(async move {
                let started = std::time::Instant::now();
                // A downloaded video's files answer from disk, online or
                // not: no data used, and the same bytes the player was
                // given when it was kept.
                let key = request_key(&path);
                let stored = match &offline {
                    Some(file) => read_stored(file, &key).await.map(|body| (file, body)),
                    None => None,
                };
                if let Some((file, body)) = stored {
                    log_video_request(&key, Verdict::ServedOffline, file.len);
                    let mut builder = dioxus::mobile::wry::http::Response::builder().status(200);
                    for (name, value) in super::offline_video::offline_headers(file) {
                        builder = builder.header(name, value);
                    }
                    let response = builder.body(body).unwrap_or_else(|e| {
                        log::warn!("pharos: proxy response build failed error={e}");
                        let mut fallback = dioxus::mobile::wry::http::Response::new(Vec::new());
                        *fallback.status_mut() = dioxus::mobile::wry::http::StatusCode::BAD_GATEWAY;
                        fallback
                    });
                    responder.respond(response);
                    return;
                }
                let fetched = tokio::time::timeout(PROXY_DEADLINE, fetch_server(&path, &headers))
                    .await
                    .unwrap_or_else(|_| {
                        Err(format!("stage=deadline timed out after {PROXY_DEADLINE:?}"))
                    });
                let response = match fetched {
                    Ok((status, back, body)) => {
                        let mut builder = dioxus::mobile::wry::http::Response::builder()
                            .status(status)
                            .header("access-control-allow-origin", "*");
                        for (name, value) in back {
                            builder = builder.header(name, value);
                        }
                        let ms = started.elapsed().as_millis();
                        log_video_request(&key, Verdict::Network, body.len() as u64);
                        if status >= 400 {
                            // The server's own refusal, passed on: no "proxy failed" line.
                            log::warn!(
                                "pharos: proxy server_status={status} segment={} bytes={} ms={ms}",
                                tv_page::proxy_segment(&path),
                                body.len()
                            );
                        } else {
                            log::debug!(
                                "pharos: proxy status={status} bytes={} ms={ms}",
                                body.len()
                            );
                        }
                        builder.body(body)
                    }
                    Err(e) => {
                        log::warn!(
                            "pharos: proxy failed segment={} path_len={} ms={} error={e}",
                            tv_page::proxy_segment(&path),
                            path.len(),
                            started.elapsed().as_millis()
                        );
                        dioxus::mobile::wry::http::Response::builder()
                            .status(503)
                            .header("retry-after", "1")
                            .body(e.into_bytes())
                    }
                };
                // Always answer: a dropped responder panics in wry too.
                let response = response.unwrap_or_else(|e| {
                    log::warn!("pharos: proxy response build failed error={e}");
                    let mut fallback = dioxus::mobile::wry::http::Response::new(Vec::new());
                    *fallback.status_mut() = dioxus::mobile::wry::http::StatusCode::BAD_GATEWAY;
                    fallback
                });
                responder.respond(response);
            });
        });
    }
}

// ---- keep the screen on (051 FR-206) ---------------------------------------

/// `PowerManager.SCREEN_BRIGHT_WAKE_LOCK | ON_AFTER_RELEASE`. The window's
/// `FLAG_KEEP_SCREEN_ON` is the usual way, but it must be set on the UI
/// thread, which this Rust code does not run on; a screen wake lock may be
/// taken from any thread, keeps the TV's screensaver away as well, and
/// needs only the normal `WAKE_LOCK` permission both manifests ask for.
const SCREEN_WAKE_FLAGS: i32 = 0x0000_000a | 0x2000_0000;

/// The app's screen wake lock, made on first use and kept for the process.
static SCREEN_WAKE: Mutex<Option<jni::refs::Global<jni::objects::JObject<'static>>>> =
    Mutex::new(None);

/// What the page wants, whatever the app's visibility.
static SCREEN_WAKE_WANTED: Mutex<Option<&'static str>> = Mutex::new(None);
/// The app is off the screen (Home, another app, the TV's input).
static SCREEN_WAKE_HIDDEN: AtomicBool = AtomicBool::new(false);

/// Keep the screen on (`Some(reason)`) or let it sleep (`None`). The lock is
/// let go while the app is hidden and taken again when it shows, while
/// wanted. Logged as `pharos: screen wake held|released|failed reason=…`.
pub fn keep_screen_on(reason: Option<&'static str>) {
    *SCREEN_WAKE_WANTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = reason;
    let hidden = SCREEN_WAKE_HIDDEN.load(Ordering::Relaxed);
    set_screen_wake(reason.filter(|_| !hidden));
}

fn screen_wake_visibility(hidden: bool) {
    SCREEN_WAKE_HIDDEN.store(hidden, Ordering::Relaxed);
    let wanted = *SCREEN_WAKE_WANTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if wanted.is_some() {
        set_screen_wake(wanted.filter(|_| !hidden));
    }
}

fn set_screen_wake(reason: Option<&'static str>) {
    let mut lock = SCREEN_WAKE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let done: Result<&'static str, String> = {
        let ctx = ndk_context::android_context();
        // SAFETY: tao put the process's JavaVM and the activity in the
        // context at start-up, and both live as long as the app.
        let vm = unsafe { jni::JavaVM::from_raw(ctx.vm().cast()) };
        vm.attach_current_thread_for_scope(|env| -> Result<&'static str, jni::errors::Error> {
            if lock.is_none() {
                let raw: jni::sys::jobject = ctx.context().cast();
                let activity = unsafe { env.as_cast_raw::<jni::objects::JObject>(&raw)? };
                let name = jni::objects::JObject::from(env.new_string("power")?);
                let manager = env
                    .call_method(
                        &activity,
                        jni::jni_str!("getSystemService"),
                        jni::jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
                        &[jni::objects::JValue::Object(&name)],
                    )
                    .and_then(|v| v.l())?;
                let tag = jni::objects::JObject::from(env.new_string("pharos:screen")?);
                let wake = env
                    .call_method(
                        &manager,
                        jni::jni_str!("newWakeLock"),
                        jni::jni_sig!("(ILjava/lang/String;)Landroid/os/PowerManager$WakeLock;"),
                        &[
                            jni::objects::JValue::Int(SCREEN_WAKE_FLAGS),
                            jni::objects::JValue::Object(&tag),
                        ],
                    )
                    .and_then(|v| v.l())?;
                // One acquire, one release: no counting.
                env.call_method(
                    &wake,
                    jni::jni_str!("setReferenceCounted"),
                    jni::jni_sig!("(Z)V"),
                    &[false.into()],
                )?;
                *lock = Some(env.new_global_ref(&wake)?);
            }
            let Some(wake) = lock.as_ref() else {
                return Ok("none");
            };
            let held = env
                .call_method(wake, jni::jni_str!("isHeld"), jni::jni_sig!("()Z"), &[])
                .and_then(|v| v.z())?;
            match (reason, held) {
                (Some(_), false) => {
                    env.call_method(wake, jni::jni_str!("acquire"), jni::jni_sig!("()V"), &[])?;
                    Ok("held")
                }
                (None, true) => {
                    env.call_method(wake, jni::jni_str!("release"), jni::jni_sig!("()V"), &[])?;
                    Ok("released")
                }
                _ => Ok("unchanged"),
            }
        })
        .map_err(|e| e.to_string())
    };
    match done {
        Ok("unchanged") => {}
        Ok(verdict) => log::info!(
            "pharos: screen wake {verdict} reason={}",
            reason.unwrap_or("none")
        ),
        Err(e) => log::warn!(
            "pharos: screen wake failed want={} error={e}",
            reason.is_some()
        ),
    }
}
