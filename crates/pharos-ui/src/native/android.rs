//! The Android TV app's I/O (spec 025): a native WebSocket carrying capnp RPC
//! (`pharos_client::connect_stream`), the QuickConnect sign-in loop, and the
//! device token in an app-private file. Every decision (backoff, what a poll
//! answer means) lives in `tv_auth`, which host tests cover; this module only
//! does the sockets and files. Nothing here logs a token or a QuickConnect
//! secret; the QuickConnect code is logged because the user must type it.

use crate::native::token_file;
use crate::native::tv_auth::{self, Action, Polled, QuickConnect};
use futures_util::{SinkExt, StreamExt};
use pharos_api::pharos_capnp::{bootstrap, login_result, quick_connect_result, session};
use pharos_client::{CallInfo, ClientError};
use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

/// The connection's driver future.
pub type RpcSystem = std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>;

/// Turns true once the connection has ended; no call on it will be answered.
pub type Closed = Rc<Cell<bool>>;

/// Why a bounded call gave no answer.
#[derive(Debug, thiserror::Error)]
pub enum NetError {
    #[error("connection closed")]
    Closed,
    #[error("no answer in time")]
    TimedOut,
    #[error(transparent)]
    Client(#[from] ClientError),
}

/// How often a waiting call looks at the closed flag.
const CLOSED_CHECK: Duration = Duration::from_millis(200);

async fn wait_closed(closed: &Closed) {
    while !closed.get() {
        tokio::time::sleep(CLOSED_CHECK).await;
    }
}

/// Run one call with a deadline. A call on a closed socket hangs instead of
/// failing, so this returns at once when `closed` is set (before or during
/// the call) and gives up after `limit`.
async fn bounded<T>(
    closed: &Closed,
    limit: Duration,
    call: impl std::future::Future<Output = Result<T, ClientError>>,
) -> Result<T, NetError> {
    if closed.get() {
        return Err(NetError::Closed);
    }
    tokio::select! {
        r = call => r.map_err(NetError::Client),
        () = wait_closed(closed) => Err(NetError::Closed),
        () = tokio::time::sleep(limit) => Err(NetError::TimedOut),
    }
}

/// Open `wss://<host>/pharos/rpc`. The returned future drives the
/// connection and must be spawned on a `LocalSet`; the flag turns true once
/// the connection has ended.
pub async fn connect(base: &str) -> Result<(bootstrap::Client, RpcSystem, Closed), String> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let url = tv_auth::rpc_url(base)?;
    let (ws, _) = tokio::time::timeout(
        tv_auth::CALL_TIMEOUT,
        tokio_tungstenite::connect_async(url.as_str()),
    )
    .await
    .map_err(|_| format!("connect {url}: timed out"))?
    .map_err(|e| format!("connect {url}: {e}"))?;
    let (mut sink, stream) = ws.split();
    let chunks = stream
        .take_while(|m| {
            // Log the error that ends the stream, as `pump` logs a failed send.
            if let Err(e) = m {
                log::warn!("ws receive: {e}");
            }
            futures_util::future::ready(m.is_ok())
        })
        .filter_map(|m| {
            futures_util::future::ready(match m {
                Ok(tokio_tungstenite::tungstenite::Message::Binary(b)) => Some(b.to_vec()),
                _ => None,
            })
        })
        .boxed_local();
    let (tx, mut rx) = futures::channel::mpsc::unbounded::<Vec<u8>>();
    let writer = pharos_client::byte_stream::ChunkWriter::new(move |bytes: &[u8]| {
        tx.unbounded_send(bytes.to_vec())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::BrokenPipe, e.to_string()))
    });
    let reader = pharos_client::byte_stream::ChunkReader::new(chunks);
    let (client, system) = pharos_client::connect_stream(reader, writer);
    let pump = async move {
        while let Some(bytes) = rx.next().await {
            if let Err(e) = sink
                .send(tokio_tungstenite::tungstenite::Message::Binary(
                    bytes.into(),
                ))
                .await
            {
                log::warn!("ws send: {e}");
                break;
            }
        }
    };
    let closed: Closed = Rc::new(Cell::new(false));
    let flag = closed.clone();
    let driven: RpcSystem = Box::pin(async move {
        tokio::select! {
            r = system => if let Err(e) = r { log::warn!("rpc ended: {e}") },
            () = pump => {}
        }
        flag.set(true);
    });
    Ok((client, driven, closed))
}

/// This app's private files directory, from its package name.
pub(crate) fn files_dir() -> Result<PathBuf, String> {
    let cmdline = std::fs::read("/proc/self/cmdline").map_err(|e| format!("cmdline: {e}"))?;
    let raw =
        String::from_utf8_lossy(cmdline.split(|b| *b == 0).next().unwrap_or_default()).into_owned();
    let package = tv_auth::package_from_cmdline(&raw)?;
    Ok(PathBuf::from(format!("/data/data/{package}/files")))
}

fn token_path() -> Result<PathBuf, String> {
    static WARNED: std::sync::Once = std::sync::Once::new();
    files_dir()
        .map(|d| d.join("device-token"))
        .inspect_err(|e| {
            WARNED.call_once(|| log::warn!("token storage unavailable: {e}"));
        })
}

/// The user id stored with the token (one file: `token_file`). `None` with
/// no readable token or no user id stored with it; the older layout's
/// sidecar is never read, as nothing says it belongs to this token.
pub fn load_token_user() -> Result<Option<String>, String> {
    Ok(token_file::read(&token_path()?)?.and_then(|s| s.user))
}

/// The user stored with the token on file, from one read, only while that
/// token is `seen`.
pub fn load_token_user_if(seen: &str) -> Result<Option<String>, String> {
    Ok(token_file::read(&token_path()?)?
        .filter(|s| s.token == seen.trim())
        .and_then(|s| s.user))
}

/// Keeps `user` with the token on file only while it is `seen`
/// (`token_file::pair`).
pub fn pair_token_user(seen: Option<&str>, user: &str) -> Result<(), String> {
    token_file::pair(&token_path()?, seen, user)
}

/// The device token as last loaded, stored or forgotten, kept in memory for
/// the server proxy, which sends it on every image request. Its lock is
/// held across each file operation and the cache update that follows it,
/// so a sign-out that completes is never followed by publishing the token
/// it removed.
static TOKEN: std::sync::Mutex<Option<Option<String>>> = std::sync::Mutex::new(None);

fn token_lock() -> std::sync::MutexGuard<'static, Option<Option<String>>> {
    TOKEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `load_token`, read from disk only the first time. Never log the value.
pub fn token() -> Option<String> {
    let mut cached = token_lock();
    // A store since (the car's QuickConnect writes the file itself) may
    // have put another token there: read it again.
    token_file::token_cached(&mut cached, || token_path().ok(), token_file::take_stale)
}

/// The stored device token, if any. Never log the value.
pub fn load_token() -> Option<String> {
    load_locked(&mut token_lock())
}

/// Reads the token behind the fence and caches it, under the cache's lock.
fn load_locked(cached: &mut Option<Option<String>>) -> Option<String> {
    token_file::load_into(cached, token_path().ok().as_deref())
}

/// The token for a download request of `owner`'s run, from one uncached
/// read of the one file (`token_file::run_token`), behind the same
/// sign-out fence as `load_token`. Never log the token.
pub fn run_token(owner: &str) -> Result<String, String> {
    let path = token_path().map_err(|e| format!("token_unreadable owner={owner} error={e}"))?;
    // The fence is read with the token, under the file's lock.
    let decided = token_file::run_token(&path, owner);
    if decided
        .as_ref()
        .is_err_and(|e| e.starts_with("signed_out_token_not_removed"))
    {
        log::info!(
            "pharos: run token verdict=refused reason=signed_out_token_not_removed owner={owner}"
        );
    }
    decided
}

/// Replaces the token file whole (`token_file::store`): the new token's user
/// is unknown until `pair_token_user`, never the previous sign-in's.
pub fn store_token(token: &str) -> Result<(), String> {
    let path = token_path()?;
    {
        let mut cached = token_lock();
        // The store replaces the fence, as every token store does.
        token_file::store(&path, token)?;
        *cached = Some(Some(token.to_owned()));
    }
    note_credentials_changed("stored");
    Ok(())
}

/// Signs out on the device: the token and its pairing go. What
/// the removal left is the verdict; a file that would not go is
/// `NotSaved`, and this process stays signed out all the same: the token
/// is not read again until a new sign-in stores one.
///
/// The sign-out operation fences the token it left on file itself, under
/// the file's lock and from the token it targeted (every token when it
/// could not name one): no store lands between it and its fence, and no
/// earlier read names the wrong token. A `NotSaved` is never reported as
/// forgotten: the media service stays signed out instead.
///
/// Every exit publishes a fence first, so no early return can skip it:
/// every token at the token file's path, or at every path when the path
/// cannot be found. The operation then narrows it to the token it left, or
/// a store replaces it. A service that connects later reads it too.
pub fn forget_token() -> token_file::SignedOut {
    token_file::forget_token_with(
        token_path,
        |_| token_file::invalidate_after_sign_out(&mut token_lock()),
        |notice| match notice {
            token_file::ServiceNotice::StaySignedOut => note_credentials_kept(),
            token_file::ServiceNotice::Reload => note_credentials_changed("forgotten"),
        },
    )
}

/// Drops the token a session ended (or a resume was refused) with, only
/// while it is still the one on file, and says what happened
/// (`token_file::end_session`): `Changed` when a sign-in replaced it since
/// (kept, for the caller to resume with), `Marked` when it would not go but
/// is marked revoked for `user`, `Unsafe` when neither could be written.
pub fn forget_refused_token(refused: &str, user: Option<&str>) -> token_file::Ended {
    let ended = 'ended: {
        let mut cached = token_lock();
        let path = match token_path() {
            Ok(path) => path,
            Err(e) => {
                // Fenced like a sign-out with no path; the notice below
                // goes once the cache's lock is released.
                *cached = Some(None);
                break 'ended token_file::end_session_path_unknown(e);
            }
        };
        let ended = token_file::end_session(&path, Some(refused), user);
        if ended == token_file::Ended::Changed {
            log::info!("pharos: token forget verdict=kept reason=token_changed_since_resume");
            return ended;
        }
        *cached = Some(None);
        // An `Unsafe` end fenced its target in the operation, the media
        // service's reads included: it is asked to stay signed out below,
        // not to reload.
        ended
    };
    if matches!(ended, token_file::Ended::Unsafe { .. }) {
        log::warn!("pharos: token forget verdict=fenced reason=token_neither_removed_nor_marked");
        note_credentials_kept();
    } else {
        note_credentials_changed("forgotten");
    }
    ended
}

/// Tells the host app a sign-out left `token` on file, neither removed nor
/// marked: the car's media service, in this same process, stays signed out
/// and refuses that token (by fingerprint) instead of reloading it.
fn note_credentials_kept() {
    let hook = super::ports::credentials_kept();
    log::warn!("pharos: credentials change=kept_unsafe action=stay_signed_out host_hook={hook}");
}

/// Tells the host app the token file changed, so the car's media service in
/// the same process re-reads it (spec 044).
fn note_credentials_changed(change: &str) {
    let hook = super::ports::credentials_changed();
    log::info!("pharos: credentials change={change} host_hook={hook}");
}

/// Connect and spawn the driver, retrying with backoff until it works.
/// `base` must already have passed `tv_auth::rpc_url`: a bad base would
/// fail every attempt, so it is refused before this loop, not retried.
async fn connect_until_up(base: &str, qc: &mut QuickConnect) -> (bootstrap::Client, Closed) {
    loop {
        match connect(base).await {
            Ok((client, system, closed)) => {
                dioxus::core::spawn_forever(system);
                return (client, closed);
            }
            Err(e) => {
                let wait = qc.retry_delay();
                log::warn!("{e}; retrying in {wait:?}");
                tokio::time::sleep(wait).await;
            }
        }
    }
}

/// `Bootstrap.resume` with a stored device token.
pub async fn resume(
    bootstrap: &bootstrap::Client,
    closed: &Closed,
    info: &CallInfo,
    token: &str,
) -> Result<session::Client, NetError> {
    let mut req = bootstrap.resume_request();
    {
        let mut params = req.get();
        info.write(params.reborrow().init_ctx());
        params.set_device_token(token);
    }
    let call = async {
        let reply = req.send().promise.await?;
        let result = reply.get()?.get_result()?;
        match result.get_status()?.which().map_err(capnp::Error::from)? {
            pharos_api::pharos_capnp::done::Ok(()) => Ok(result.get_session()?),
            pharos_api::pharos_capnp::done::Error(e) => Err(ClientError::from_api(e?)),
        }
    };
    bounded(closed, tv_auth::CALL_TIMEOUT, call).await
}

/// `Bootstrap.login` with a name and password; the device token to
/// `store_token`. Never log the password or the token.
pub async fn login(
    bootstrap: &bootstrap::Client,
    closed: &Closed,
    info: &CallInfo,
    name: &str,
    password: &str,
) -> Result<String, NetError> {
    let mut req = bootstrap.login_request();
    {
        let mut params = req.get();
        info.write(params.reborrow().init_ctx());
        params.set_name(name);
        params.set_password(password);
    }
    let call = async {
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            login_result::Ok(ok) => text(ok?.get_device_token()),
            login_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    };
    bounded(closed, tv_auth::CALL_TIMEOUT, call).await
}

/// The server address stored in the app's private `server` file, if any;
/// `tv_page::server_base` checks it.
pub fn load_server() -> Option<String> {
    let path = files_dir().ok()?.join("server");
    std::fs::read_to_string(path).ok()
}

/// FR-901 — writes (or with `None` removes) the app's `server` file, which
/// the car service reads too (`pharos_content::credentials::SERVER_FILE`):
/// written whole, then renamed into place.
pub fn store_server(server: Option<&str>) -> Result<(), String> {
    let path = files_dir()?.join("server");
    let Some(server) = server else {
        return match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("server file: {e}")),
        };
    };
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, server)
        .and_then(|()| std::fs::rename(&tmp, &path))
        .map_err(|e| format!("server file: {e}"))
}

/// FR-901 — the markers a server change leaves for the next start: the
/// address screen shows (`ask-server`), and the downloads from the old
/// server go before anything opens them (`wipe-video`, and `wipe-audio-cache`,
/// read by the car service as `pharos_content::credentials::WIPE_AUDIO_FILE`).
pub use pharos_content::credentials::{WIPE_AUDIO_FILE, WIPE_VIDEO_FILE};

/// Marks a server change, as one record written whole
/// (`pharos_content::credentials::commit_server_change`): all or an error,
/// and an error leaves nothing the next start would act on.
pub fn mark_server_change() -> Result<(), String> {
    let dir = files_dir()?;
    pharos_content::credentials::commit_server_change(&dir)
        .map_err(|e| format!("server change record: {e}"))
}

/// Marks a start with no server recorded as a server change
/// (`pharos_content::credentials::mark_unrecorded_server`), once a process:
/// an older build's compiled-in server left a sign-in and downloads with no
/// address saying whose they are. `Ok(true)` when this call marked one.
///
/// Only a success is kept: a failed write is tried again by the next
/// caller, so a store whose opening was refused for it can open once the
/// storage recovers, without a restart (CodeRabbit 5082269663).
pub fn mark_unrecorded_server(build: Option<&str>) -> Result<bool, String> {
    static MARKED: std::sync::Mutex<Option<bool>> = std::sync::Mutex::new(None);
    let mut held = MARKED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(marked) = *held {
        return Ok(marked);
    }
    let dir = files_dir()?;
    let marked = pharos_content::credentials::mark_unrecorded_server(&dir, build)
        .map_err(|e| format!("server change record: {e}"));
    log::info!(
        "pharos: unrecorded server verdict={} build_names_server={}",
        match &marked {
            Ok(true) => "marked_as_change",
            Ok(false) => "recorded",
            Err(_) => "mark_failed",
        },
        build.is_some_and(|b| !b.trim().is_empty())
    );
    if let Ok(done) = marked {
        *held = Some(done);
    }
    marked
}

/// Whether a server change asked for the address screen and no address has
/// been given since.
pub fn ask_server_pending() -> bool {
    files_dir().is_ok_and(|d| pharos_content::credentials::ask_server_pending(&d))
}

/// Removes `tree` if a server change marked it with `marker`, keeping the
/// marker until it is gone; `Err` while the tree is still there.
pub fn clear_marked(
    marker: &str,
    tree: &std::path::Path,
) -> Result<pharos_content::credentials::Cleared, String> {
    let dir = files_dir()?;
    pharos_content::credentials::clear_marked(&dir, marker, tree)
}

/// A preference's file: `pref-` and the key, kept to safe file name bytes.
fn pref_path(key: &str) -> Result<PathBuf, String> {
    let name: String = key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    Ok(files_dir()?.join(format!("pref-{name}")))
}

const GROUP_DEVICE_KEY: &str = "pharos.group.device";

/// This TV's device id for group calls, the twin of the web's per-tab id: the
/// server keys a member by user and device. Kept as a preference so a restart
/// is the same member; if it cannot be read or kept, this run's id still works.
/// A failed read never overwrites the stored id: that would make the TV a new
/// member after a transient error.
pub fn group_device() -> String {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        let keep = match load_pref(GROUP_DEVICE_KEY) {
            Ok(Some(id)) if tv_auth::is_group_device(&id) => return id,
            Ok(_) => true,
            Err(e) => {
                log::warn!("group device id: {e}; using one for this run only");
                false
            }
        };
        let id = tv_auth::new_group_device(random_u64());
        if keep {
            if let Err(e) = store_pref(GROUP_DEVICE_KEY, &id) {
                log::warn!("group device id: {e}");
            }
        }
        id
    })
    .clone()
}

/// 64 bits that differ between installs: std's per-process random hash keys
/// mixed with the time. Not for secrets; only to tell two TVs apart.
fn random_u64() -> u64 {
    use std::hash::{BuildHasher as _, Hasher as _};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    if let Ok(d) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        h.write_u128(d.as_nanos());
    }
    h.finish()
}

/// `localStorage.getItem`'s twin.
pub fn load_pref(key: &str) -> Result<Option<String>, String> {
    match std::fs::read_to_string(pref_path(key)?) {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("pref {key}: {e}")),
    }
}

/// `localStorage.setItem`'s twin: written whole, then renamed into place.
pub fn store_pref(key: &str, value: &str) -> Result<(), String> {
    let path = pref_path(key)?;
    let dir = path.parent().ok_or("pref path has no directory")?;
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, value)
        .and_then(|()| std::fs::rename(&tmp, &path))
        .map_err(|e| format!("pref {key}: {e}"))
}

fn text(t: capnp::Result<capnp::text::Reader<'_>>) -> Result<String, ClientError> {
    Ok(t?
        .to_string()
        .map_err(|e| capnp::Error::failed(e.to_string()))?)
}

/// The code to show and the secret to poll with.
pub async fn quick_connect_initiate(
    bootstrap: &bootstrap::Client,
    closed: &Closed,
    info: &CallInfo,
) -> Result<(String, String), NetError> {
    let mut req = bootstrap.quick_connect_initiate_request();
    info.write(req.get().init_ctx());
    let call = async {
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            quick_connect_result::Pending(p) => {
                let p = p?;
                Ok((text(p.get_code())?, text(p.get_secret())?))
            }
            quick_connect_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    };
    bounded(closed, tv_auth::CALL_TIMEOUT, call).await
}

/// One QuickConnect poll, as a `Polled` for `tv_auth` to judge.
pub async fn quick_connect_poll(
    bootstrap: &bootstrap::Client,
    closed: &Closed,
    info: &CallInfo,
    secret: &str,
) -> Polled<(session::Client, String)> {
    let mut req = bootstrap.quick_connect_poll_request();
    {
        let mut params = req.get();
        info.write(params.reborrow().init_ctx());
        params.set_secret(secret);
    }
    let call = async {
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            login_result::Ok(ok) => {
                let ok = ok?;
                Ok(Polled::Approved((
                    ok.get_session()?,
                    text(ok.get_device_token())?,
                )))
            }
            login_result::Error(e) => match ClientError::from_api(e?) {
                ClientError::Api { kind, reason, .. } => Ok(Polled::from_api_error(kind, &reason)),
                other => Err(other),
            },
        }
    };
    match bounded(closed, tv_auth::POLL_TIMEOUT, call).await {
        Ok(polled) => polled,
        Err(NetError::Closed) => Polled::Closed,
        Err(NetError::TimedOut) => Polled::TimedOut,
        Err(NetError::Client(e)) if e.is_disconnected() => Polled::Closed,
        Err(NetError::Client(e)) => Polled::Failed(e.to_string()),
    }
}

/// A signed-in connection from QuickConnect.
pub struct SignedIn {
    pub client: bootstrap::Client,
    pub closed: Closed,
    pub session: session::Client,
    /// The device token to `store_token`.
    pub token: String,
}

/// Sign in by QuickConnect: mint a code, hand it to `show_code`, and poll
/// until someone approves it. Runs until approved (drop the future to
/// cancel); a server address that is not `https://` is an error at once. The server closes a socket not signed in within 30 s, so this
/// reconnects, with backoff, only once the socket has closed; a code that
/// expires (`notFound`) is replaced by a new one. Must run on the Dioxus
/// runtime, which drives the connection.
pub async fn quick_connect_sign_in(
    base: &str,
    info: &CallInfo,
    mut show_code: impl FnMut(&str),
) -> Result<SignedIn, String> {
    // A bad server address is permanent: refuse it now instead of retrying
    // the socket forever.
    tv_auth::rpc_url(base)?;
    let mut qc = QuickConnect::new();
    let mut link: Option<(bootstrap::Client, Closed)> = None;
    loop {
        if link.as_ref().is_some_and(|(_, closed)| closed.get()) {
            link = None;
        }
        // The secret survives a reconnect: the server accepts it from a new
        // connection. Only `notFound` (see `tv_auth`) drops it.
        let (client, closed) = match &link {
            Some(l) => l.clone(),
            None => {
                let l = connect_until_up(base, &mut qc).await;
                link = Some(l.clone());
                l
            }
        };
        if qc.secret().is_none() {
            match quick_connect_initiate(&client, &closed, info).await {
                Ok((code, new_secret)) => {
                    log::info!("quickconnect code: {code}");
                    show_code(&code);
                    qc.on_minted(new_secret);
                }
                Err(e) => {
                    let wait = qc.retry_delay();
                    log::warn!("quickconnect initiate: {e}; retrying in {wait:?}");
                    tokio::time::sleep(wait).await;
                    continue;
                }
            }
        }
        let Some(current) = qc.secret().map(str::to_owned) else {
            continue;
        };
        let polled = quick_connect_poll(&client, &closed, info, &current).await;
        match qc.on_poll(&polled) {
            Action::Finish => {
                if let Polled::Approved((session, token)) = polled {
                    return Ok(SignedIn {
                        client,
                        closed,
                        session,
                        token,
                    });
                }
                // `on_poll` finishes only on `Approved`; if that ever changes,
                // say so and keep polling rather than spin.
                log::warn!("quickconnect: finished without an approval; polling again");
                tokio::time::sleep(tv_auth::POLL_INTERVAL).await;
            }
            Action::PollAfter(wait) => {
                if let Polled::Failed(e) = &polled {
                    log::warn!("quickconnect poll: {e}");
                }
                tokio::time::sleep(wait).await;
            }
            Action::RemintAfter(wait) => {
                log::info!("quickconnect code expired; new code in {wait:?}");
                tokio::time::sleep(wait).await;
            }
            Action::ReconnectAfter(wait) => {
                log::warn!("quickconnect socket closed; reconnecting in {wait:?}");
                link = None;
                tokio::time::sleep(wait).await;
            }
        }
    }
}
