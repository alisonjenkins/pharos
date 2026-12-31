//! The blocking facade the JNI layer calls, and the worker thread behind it.
//!
//! JNI callbacks are synchronous and capnp-rpc is not `Send`, so one thread
//! per [`Library`] runs a current-thread runtime and owns the connection;
//! callers send it a command and wait with a deadline. A call that gets no
//! answer returns an error naming the call, never hangs the binder thread.

use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pharos_api::pharos_capnp::{bootstrap, session};
use pharos_client::api::{ItemRef, MediaToken};
use pharos_client::offline_progress::{self, PendingPlay};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

use super::cache::{self, Cache, Download, MusicPending, OfflineSummary, MIN_FREE_BYTES};
use super::error::ContentError;
use super::id::NodeId;
use super::net::{self, Closed, NativeCatalogue};
use super::node::{Node, Urls};
use super::offline_queue::{self, Store};
use super::prefetch::{Downloader, ResolveError, Resolver, Tuning};
use super::token;
use super::tree;
use pharos_client::tv_auth::{self, Action, Polled, QuickConnect};

/// Where sign-in stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthState {
    /// No usable device token and no code yet.
    SignedOut,
    /// A QuickConnect code is waiting for approval in the Pharos web UI.
    Pending {
        code: String,
    },
    SignedIn,
}

#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    /// Longest one browse, node or search call may take in all.
    pub command: Duration,
    /// Longest a browse waits for a QuickConnect code to exist.
    pub code: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            command: tv_auth::CALL_TIMEOUT,
            code: tv_auth::CALL_TIMEOUT,
        }
    }
}

/// Ask for a new media token when the current one has less than this left.
const TOKEN_REFRESH_MARGIN_MS: u64 = 5 * 60 * 1000;

/// Extra time the caller waits past the worker's own deadline, so the
/// worker's error (which names the call) wins over a bare channel timeout.
const REPLY_SLACK: Duration = Duration::from_secs(2);

type Hook = Arc<dyn Fn(&AuthState) + Send + Sync>;

struct Inner {
    auth: AuthState,
    /// The last connect or poll failure, named in "no code" errors.
    last_error: String,
    hook: Option<Hook>,
}

struct Shared {
    inner: Mutex<Inner>,
    changed: Condvar,
    /// A progress report waits in the worker's queue. While it does, newer
    /// playing and paused reports are skipped, so a slow server never piles
    /// them up in front of the car's browsing.
    progress_queued: AtomicBool,
    /// Places played offline, waiting for the server (ADR-0167).
    pending: Store,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_auth(&self, auth: AuthState) {
        let hook = {
            let mut g = self.lock();
            if g.auth == auth {
                return;
            }
            g.auth = auth.clone();
            g.hook.clone()
        };
        self.changed.notify_all();
        log::info!("auth state: {}", describe(&auth));
        if let Some(h) = hook {
            h(&auth);
        }
    }

    fn set_error(&self, why: String) {
        self.lock().last_error = why;
    }
}

/// The state without the code's value in the generic log line is not needed:
/// the code is shown to the user on purpose.
fn describe(a: &AuthState) -> String {
    match a {
        AuthState::SignedOut => "signed out".into(),
        AuthState::Pending { code } => format!("waiting for approval of code {code}"),
        AuthState::SignedIn => "signed in".into(),
    }
}

enum Op {
    Children(NodeId),
    Node(NodeId),
    Book(ItemRef),
    Progress(ItemRef, u64, tree::Progress),
    /// Send the places played offline to the server (ADR-0167): the phone is
    /// back online.
    FlushProgress,
    Search(String),
    SignOut,
    Reload,
    /// Another part of the process signed out but could neither remove nor
    /// mark the token with this fingerprint ([`token::fingerprint`]): stay
    /// signed out, and refuse that token until a different one is stored.
    StaySignedOut,
}

impl Op {
    fn name(&self) -> String {
        match self {
            Op::Children(id) => format!("browse {id}"),
            Op::Node(id) => format!("node {id}"),
            Op::Book(a) => format!("book {a}"),
            Op::Progress(id, at, p) => format!("progress {} {id} at_ms={at}", p.label()),
            Op::FlushProgress => "send offline progress".into(),
            Op::Search(q) => format!("search {q:?}"),
            Op::SignOut => "sign out".into(),
            Op::Reload => "reload credentials".into(),
            Op::StaySignedOut => "stay signed out".into(),
        }
    }
}

enum Out {
    Nodes(Vec<Node>),
    Ranked(Vec<Node>, tree::SearchReport),
    One(Node),
    Book(tree::Book),
    Done,
}

struct Cmd {
    op: Op,
    reply: mpsc::Sender<Result<Out, ContentError>>,
}

/// A signed-in library of one Pharos server. Cheap calls, safe from any
/// thread; dropping it stops the worker.
pub struct Library {
    tx: UnboundedSender<Cmd>,
    shared: Arc<Shared>,
    timeouts: Timeouts,
    server: String,
    /// Set by [`Library::enable_cache`]; without it nothing is kept offline.
    offline: OnceLock<Offline>,
    queues: Mutex<Queues>,
    online: AtomicBool,
    /// What the platform's network callback last said.
    network_up: AtomicBool,
    /// The platform has reported the network at least once. Until it has,
    /// `online` is only a default, so restored pin downloads wait.
    network_known: AtomicBool,
    /// Restored pins were queued (once, after the state is known).
    pins_resumed: AtomicBool,
    /// The cache has been told what other downloads hold (or there is no
    /// hook to tell it): until then restored pins must not queue, or they
    /// would write before the cap counts the video.
    outside_ready: AtomicBool,
    /// What other downloads hold of the cache's cap; applied to the cache
    /// when it is enabled, or at once if it already is.
    outside_used: Mutex<Option<cache::OutsideUsed>>,
}

/// The audio cache and the thread that fills it.
struct Offline {
    cache: Arc<Cache>,
    downloader: Downloader,
}

/// A track, not a playable book's "Continue" row: only tracks are queued,
/// pinned or downloaded.
fn is_track_id(id: &str) -> bool {
    matches!(NodeId::parse(id), Ok(NodeId::Track(_)))
}

/// Which album or mix each track was last listed in, in play order.
#[derive(Default)]
struct Queues {
    lists: HashMap<String, Vec<String>>,
    container_of: HashMap<String, String>,
}

impl Queues {
    fn note(&mut self, container: &str, nodes: impl IntoIterator<Item = (String, bool)>) {
        let tracks: Vec<String> = nodes
            .into_iter()
            .filter_map(|(id, playable)| (playable && is_track_id(&id)).then_some(id))
            .collect();
        for t in &tracks {
            self.container_of.insert(t.clone(), container.to_owned());
        }
        self.lists.insert(container.to_owned(), tracks);
    }

    fn after(&self, track: &str) -> Vec<String> {
        let Some(list) = self.container_of.get(track).and_then(|c| self.lists.get(c)) else {
            return Vec::new();
        };
        match list.iter().position(|t| t == track) {
            Some(i) => list.iter().skip(i.saturating_add(1)).cloned().collect(),
            None => Vec::new(),
        }
    }
}

/// Containers whose children are the tracks to play on from.
fn is_track_list(id: NodeId) -> bool {
    matches!(id, NodeId::Album(_) | NodeId::Mix(_))
}

/// The server could not be reached or did not answer, as opposed to
/// answering "no".
fn is_unreachable(e: &ContentError) -> bool {
    matches!(
        e,
        ContentError::Timeout { .. }
            | ContentError::Closed { .. }
            | ContentError::Connect { .. }
            | ContentError::Rpc { .. }
            | ContentError::NoCode { .. }
    )
}

fn wait_reply(
    timeouts: &Timeouts,
    name: &str,
    rx: &mpsc::Receiver<Result<Out, ContentError>>,
) -> Result<Out, ContentError> {
    match rx.recv_timeout(timeouts.command + REPLY_SLACK) {
        Ok(r) => r,
        Err(mpsc::RecvTimeoutError::Timeout) => Err(ContentError::Timeout {
            op: name.to_owned(),
            secs: (timeouts.command + REPLY_SLACK).as_secs(),
        }),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(ContentError::WorkerGone),
    }
}

/// A fresh stream URL for the downloader, which runs on its own thread.
fn resolve_stream(
    tx: &UnboundedSender<Cmd>,
    timeouts: &Timeouts,
    id: &str,
) -> Result<String, ResolveError> {
    let nid = NodeId::parse(id).map_err(|e| ResolveError::Permanent(e.to_string()))?;
    let op = Op::Node(nid);
    let name = op.name();
    let (rtx, rrx) = mpsc::channel();
    tx.send(Cmd { op, reply: rtx })
        .map_err(|_| ResolveError::Permanent(ContentError::WorkerGone.to_string()))?;
    match wait_reply(timeouts, &name, &rrx) {
        Ok(Out::One(n)) => n
            .stream_url
            .ok_or_else(|| ResolveError::Permanent(format!("{id} has no stream url"))),
        Ok(_) => Err(ResolveError::Permanent("unexpected reply".into())),
        Err(e) if is_unreachable(&e) => Err(ResolveError::Transient(e.redacted())),
        // Not signed in yet: QuickConnect is running, and a download that gave
        // up now (restored pins at start-up) would never be asked for again.
        Err(ContentError::NeedsSignIn) => Err(ResolveError::Transient(
            ContentError::NeedsSignIn.redacted(),
        )),
        Err(e) => Err(ResolveError::Permanent(e.redacted())),
    }
}

impl Library {
    /// Start the worker for `server_url` (`https://host[:port]`) with the
    /// device token kept in `token_path`. No network I/O happens until the
    /// first call; a missing or revoked token starts QuickConnect.
    pub fn connect(server_url: &str, token_path: &Path) -> Result<Self, ContentError> {
        Self::connect_with(server_url, token_path, Timeouts::default())
    }

    pub fn connect_with(
        server_url: &str,
        token_path: &Path,
        timeouts: Timeouts,
    ) -> Result<Self, ContentError> {
        net::rpc_url(server_url)?;
        let shared = Arc::new(Shared {
            inner: Mutex::new(Inner {
                auth: AuthState::SignedOut,
                last_error: "not tried yet".into(),
                hook: None,
            }),
            changed: Condvar::new(),
            progress_queued: AtomicBool::new(false),
            pending: Store::in_dir(token_path.parent().unwrap_or_else(|| Path::new(""))),
        });
        if token::load(token_path)?.is_some() {
            log::info!("device token found at {}", token_path.display());
        }
        let (tx, rx) = unbounded_channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let base = server_url.trim_end_matches('/').to_owned();
        let token_path = token_path.to_owned();
        let for_worker = shared.clone();
        let limit = timeouts.command;
        // The worker holds capnp capabilities, which are not `Send`, so it is
        // built on its own thread from parts that are.
        std::thread::Builder::new()
            .name("pharos-content".into())
            .spawn(move || {
                let worker = Worker {
                    base,
                    token_path,
                    shared: for_worker,
                    link: None,
                    owner_token: None,
                    sync: None,
                    qc: None,
                    qc_gen: 0,
                    qc_approved: Arc::default(),
                    sign_out_retry: None,
                    limit,
                };
                worker.run_thread(rx, ready_tx)
            })
            .map_err(|e| ContentError::Rpc {
                op: "start the content worker".into(),
                why: e.to_string(),
            })?;
        ready_rx.recv().map_err(|_| ContentError::WorkerGone)??;
        Ok(Self {
            tx,
            shared,
            timeouts,
            server: server_url.to_owned(),
            offline: OnceLock::new(),
            queues: Mutex::new(Queues::default()),
            online: AtomicBool::new(true),
            network_up: AtomicBool::new(true),
            network_known: AtomicBool::new(false),
            pins_resumed: AtomicBool::new(false),
            outside_ready: AtomicBool::new(false),
            outside_used: Mutex::new(None),
        })
    }

    pub fn auth_state(&self) -> AuthState {
        self.shared.lock().auth.clone()
    }

    /// Call `f` (from the worker thread) whenever sign-in changes, so the
    /// JNI layer can `notifyChildrenChanged` once a code is approved.
    pub fn on_auth_change(&self, f: impl Fn(&AuthState) + Send + Sync + 'static) {
        self.shared.lock().hook = Some(Arc::new(f));
    }

    /// What `media_id` holds. Signed out, every node holds the sign-in row
    /// carrying the QuickConnect code.
    ///
    /// With the cache enabled, a listing that cannot be fetched because the
    /// server is unreachable (or [`Library::set_online`] said so) is answered
    /// from the last one seen; an album or mix then shows only the tracks
    /// that are on the phone.
    pub fn children(&self, media_id: &str) -> Result<Vec<Node>, ContentError> {
        let id = NodeId::parse(media_id)?;
        if !self.online.load(Ordering::SeqCst) {
            if let Some(nodes) = self.offline_children(media_id, id) {
                return Ok(nodes);
            }
        }
        match self.nodes_or_sign_in(Op::Children(id)) {
            Ok(nodes) => {
                self.note_listing(media_id, id, &nodes);
                Ok(nodes)
            }
            Err(e) if is_unreachable(&e) => self.offline_children(media_id, id).ok_or(e),
            Err(e) => Err(e),
        }
    }

    /// One node, with a fresh stream URL for a track.
    pub fn node(&self, media_id: &str) -> Result<Node, ContentError> {
        let id = NodeId::parse(media_id)?;
        match self.call(Op::Node(id))? {
            Out::One(n) => Ok(n),
            _ => Err(ContentError::WorkerGone),
        }
    }

    /// Tells the server, without waiting, that the track `media_id` is at
    /// `at_ms`, so the phone and any other device resume there. Offline, the
    /// place is kept on this phone and sent when the server is reachable
    /// again, merged by when it was played (ADR-0167): see
    /// [`Library::queue_offline`].
    pub fn progress(
        &self,
        media_id: &str,
        at_ms: u64,
        p: tree::Progress,
    ) -> Result<(), ContentError> {
        let NodeId::Track(id) = NodeId::parse(media_id)? else {
            return Err(ContentError::BadId(format!("{media_id} is not a track")));
        };
        if !self.online.load(Ordering::SeqCst) {
            let outcome = self.queue_offline(id, at_ms, p);
            log::info!(
                "car progress {} {id} at_ms={at_ms}: outcome={outcome}",
                p.label()
            );
            return Ok(());
        }
        let queued = self.shared.progress_queued.swap(true, Ordering::SeqCst);
        if queued && p != tree::Progress::Stopped {
            log::info!(
                "car progress {} {id} at_ms={at_ms}: outcome=skipped_busy",
                p.label()
            );
            return Ok(());
        }
        // Nobody waits for the reply: the worker logs the outcome.
        let (reply, _) = mpsc::channel();
        self.tx
            .send(Cmd {
                op: Op::Progress(id, at_ms, p),
                reply,
            })
            .map_err(|_| ContentError::WorkerGone)
    }

    /// Keeps a place reported while offline. Every tick is kept (the queue
    /// holds the newest per item); only a pause or a stop is logged as a
    /// record, so a long listen does not fill the log. A place of 0 (a part
    /// starting over) is not a place to send and would replace a real one,
    /// as in the app's own queue. The outcome names why nothing was kept when
    /// nothing was.
    fn queue_offline(&self, id: ItemRef, at_ms: u64, p: tree::Progress) -> &'static str {
        if at_ms == 0 {
            return "skipped_offline_start";
        }
        let Some(user) = self.shared.pending.user() else {
            return "skipped_offline_no_user";
        };
        let play = PendingPlay {
            user,
            item: id.to_string(),
            position_ms: at_ms,
            finished: false,
            at_ms: i64::try_from(now_ms()).unwrap_or(i64::MAX),
        };
        if p != tree::Progress::Playing {
            log::info!("{}", offline_progress::log_line(&play, "queued"));
        }
        self.shared.pending.queue(play);
        "queued_offline"
    }

    /// Every part of the book `media_id` (an `album/` id) and the one to
    /// continue from. Offline, the parts last listed, from the first.
    pub fn book(&self, media_id: &str) -> Result<tree::Book, ContentError> {
        let id = NodeId::parse(media_id)?;
        let NodeId::Album(a) = id else {
            return Err(ContentError::BadId(format!("{media_id} is not a book")));
        };
        let why = if self.online.load(Ordering::SeqCst) {
            match self.call(Op::Book(a)) {
                Ok(Out::Book(b)) => return Ok(b),
                Ok(_) => return Err(ContentError::WorkerGone),
                Err(e) if is_unreachable(&e) => e,
                Err(e) => return Err(e),
            }
        } else {
            ContentError::Cache {
                op: format!("book {media_id}"),
                why: "offline".into(),
            }
        };
        let parts: Vec<Node> = self
            .offline_children(media_id, id)
            .unwrap_or_default()
            .into_iter()
            .filter(|n| n.playable && is_track_id(&n.id))
            .collect();
        log::info!(
            "car book {a} offline parts={} start=0: {}",
            parts.len(),
            why.redacted()
        );
        if parts.is_empty() {
            return Err(why);
        }
        Ok(tree::Book { parts, start: 0 })
    }

    /// Songs, albums and artists matching a spoken request.
    pub fn search(&self, query: &str) -> Result<Vec<Node>, ContentError> {
        self.nodes_or_sign_in(Op::Search(query.to_owned()))
    }

    /// [`Library::search`] with how it ranked, for deciding whether to play
    /// the top result unasked. Signed out, the report is `None` and the
    /// nodes are the sign-in rows.
    pub fn search_ranked(
        &self,
        query: &str,
    ) -> Result<(Vec<Node>, Option<tree::SearchReport>), ContentError> {
        match self.call(Op::Search(query.to_owned())) {
            Ok(Out::Ranked(n, r)) => Ok((n, Some(r))),
            Ok(_) => Err(ContentError::WorkerGone),
            Err(ContentError::NeedsSignIn) => Ok((self.sign_in_rows()?, None)),
            Err(other) => Err(other),
        }
    }

    /// Forget the device token and drop the connection.
    pub fn sign_out(&self) -> Result<(), ContentError> {
        self.call(Op::SignOut).map(|_| ())
    }

    /// Re-read the device token file after the phone app signed in or out,
    /// so the car follows without a code. Signed in resumes at once; no token
    /// leaves the car signed out until it is next browsed. The server stays
    /// the one given to [`Library::connect`].
    pub fn reload_credentials(&self) -> Result<(), ContentError> {
        self.call(Op::Reload).map(|_| ())
    }

    /// The app signed out but its token could be neither removed nor
    /// marked revoked: the service drops its link and stays signed out. The
    /// sign-out fenced that token already, in the operation that left it
    /// ([`token::end_session`]), so every read here refuses it until a
    /// sign-in stores another.
    pub fn stay_signed_out(&self) -> Result<(), ContentError> {
        self.call(Op::StaySignedOut).map(|_| ())
    }

    /// Keep the listing for offline browse and remember the play order.
    fn note_listing(&self, media_id: &str, id: NodeId, nodes: &[Node]) {
        let signed_out = nodes.iter().any(|n| n.id == NodeId::SignIn.to_string());
        if signed_out || nodes.is_empty() {
            return;
        }
        if is_track_list(id) {
            self.queues
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .note(media_id, nodes.iter().map(|n| (n.id.clone(), n.playable)));
        }
        if let Some(o) = self.offline.get() {
            o.cache.save_listing(media_id, nodes);
        }
    }

    fn offline_children(&self, media_id: &str, id: NodeId) -> Option<Vec<Node>> {
        let cache = &self.offline.get()?.cache;
        let rows = cache.load_listing(media_id)?;
        let total = rows.len();
        let nodes: Vec<Node> = rows
            .iter()
            .filter(|r| !(is_track_list(id) && r.playable && !cache.is_complete(&r.id)))
            .map(|r| r.to_node())
            .collect();
        log::info!(
            "browse offline id={media_id} snapshot_rows={total} shown={}",
            nodes.len()
        );
        Some(nodes)
    }

    /// Start keeping tracks in `dir` and downloading ahead. The cap is the
    /// one last given to [`Library::set_cache_cap`], else `default_cap`
    /// (see [`super::cache::DEFAULT_CAP_BYTES`]). Call once after
    /// [`Library::connect`]; calling again is a no-op.
    pub fn enable_cache(&self, dir: &Path, default_cap: u64) -> Result<(), ContentError> {
        self.enable_cache_with(dir, default_cap, || {}, || {}, || {})
    }

    /// [`Library::enable_cache`] with seams for tests: `before_publish` runs
    /// just before the downloader is published (a network change lands
    /// there), `between_read_and_apply` between reading the outside hook and
    /// applying it, and `after_publish` once the downloader is reachable but
    /// before the enable is finished.
    fn enable_cache_with(
        &self,
        dir: &Path,
        default_cap: u64,
        before_publish: impl FnOnce(),
        between_read_and_apply: impl FnOnce(),
        after_publish: impl FnOnce(),
    ) -> Result<(), ContentError> {
        if self.offline.get().is_some() {
            return Ok(());
        }
        let (cap_bytes, source) = match cache::saved_cap(dir) {
            Some(c) => (c, "saved"),
            None => (default_cap, "default"),
        };
        log::info!("cache cap bytes={cap_bytes} source={source}");
        let cache = Arc::new(Cache::open(dir, cap_bytes)?);
        let (tx, timeouts) = (self.tx.clone(), self.timeouts);
        let resolve: Resolver = Arc::new(move |id| resolve_stream(&tx, &timeouts, id));
        let downloader = Downloader::start(cache.clone(), resolve, Tuning::default())?;
        {
            let mut q = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
            for (container, rows) in cache.all_listings() {
                if NodeId::parse(&container).is_ok_and(is_track_list) {
                    q.note(&container, rows.into_iter().map(|r| (r.id, r.playable)));
                }
            }
        }
        downloader.set_online(self.online.load(Ordering::SeqCst));
        // The pending hook is applied before the downloader is published: a
        // `prefetch` that reaches it at once must already see what video
        // holds, never the empty default. The lock is held from the read
        // through the publish, as `set_outside_used` holds it from its store
        // through its apply: a hook set meanwhile waits, then finds the cache
        // published and applies itself, so the older one read here can never
        // land over it.
        {
            let outside = cache::lock_noting(&self.outside_used);
            between_read_and_apply();
            let hook = if let Some(outside) = outside.clone() {
                cache.set_outside_used(outside);
                "pending"
            } else {
                "none"
            };
            before_publish();
            let _ = self.offline.set(Offline {
                cache: cache.clone(),
                downloader,
            });
            log::info!("cache enabled outside_hook={hook} applied=before_publish");
            after_publish();
            self.outside_ready.store(true, Ordering::SeqCst);
        }
        // A `set_online` that landed before the downloader was published
        // could not reach it. Re-apply the state now it can, before pins run.
        self.apply_online();
        self.resume_pins_when_known();
        Ok(())
    }

    /// Keep at most `cap_bytes` of music from now on, and after a restart.
    /// A smaller cap evicts least recently played tracks at once.
    pub fn set_cache_cap(&self, cap_bytes: u64) -> Result<(), ContentError> {
        let Some(o) = self.offline.get() else {
            return Err(ContentError::Cache {
                op: "set cap".into(),
                why: format!("bytes={cap_bytes}: the cache is not enabled"),
            });
        };
        o.cache.set_cap(cap_bytes).map(|_| ())
    }

    /// Count what `used` reports against the cache's cap: bytes that other
    /// downloads (the phone's offline video) hold of the one shared budget.
    /// They are never evicted from here; only music goes, so music cannot
    /// push the total past the cap. Applied when the cache is enabled, or
    /// now if it is. `used` runs under the cache's lock and must not call
    /// back into the library.
    pub fn set_outside_used(&self, used: cache::OutsideUsed) {
        // Stored and applied under one hold, so two callers (or this and
        // `enable_cache`) cannot leave the cache with the older of two hooks.
        let mut slot = cache::lock_noting(&self.outside_used);
        *slot = Some(used.clone());
        if let Some(o) = self.offline.get() {
            o.cache.set_outside_used(used);
        }
    }

    /// What music writes the cache has approved still have to add to the
    /// disk, for a host admitting its own downloads against the same free
    /// space; 0 with no cache. Read under [`admission_guard`].
    pub fn music_outstanding_bytes(&self) -> u64 {
        self.offline.get().map_or(0, |o| o.cache.reserved_bytes())
    }

    /// Bytes music's in-flight downloads have written to `.part` files:
    /// part of the cap, not of the free-space check (free space already
    /// lacks them). Read after [`music_outstanding_bytes`], under
    /// [`admission_guard`]; 0 with no cache, None when the parts could not
    /// all be read (a host refuses new downloads until they can).
    pub fn music_in_progress_bytes(&self) -> Option<u64> {
        self.offline
            .get()
            .map_or(Some(0), |o| o.cache.in_progress_bytes())
    }

    /// What music's approved writes still owe and what its in-flight
    /// downloads have written, from one read of each `.part`
    /// ([`crate::cache::Cache::pending`]). Read under [`admission_guard`],
    /// before any free-space probe; nothing in flight with no cache.
    pub fn music_pending(&self) -> MusicPending {
        self.offline
            .get()
            .map_or(MusicPending::NONE, |o| o.cache.pending())
    }

    /// Whether the music cache is enabled: it is what the cap, the free
    /// space guard and the music's bytes are read from.
    pub fn cache_enabled(&self) -> bool {
        self.offline.get().is_some()
    }

    /// The cap in force, when the cache is enabled.
    pub fn cache_cap(&self) -> Option<u64> {
        self.offline.get().map(|o| o.cache.cap())
    }

    /// Cap, use and free space for a settings screen, when the cache is
    /// enabled. `free_bytes` is `None` when the filesystem cannot be read.
    pub fn offline_summary(&self) -> Option<OfflineSummary> {
        let c = &self.offline.get()?.cache;
        Some(OfflineSummary {
            cap_bytes: c.cap(),
            used_bytes: c.used_bytes(),
            free_bytes: c.free_bytes().ok(),
            min_free_bytes: MIN_FREE_BYTES,
        })
    }

    /// Every pinned album or mix with its tracks' state. Empty when the cache
    /// is not enabled.
    pub fn downloads(&self) -> Vec<Download> {
        self.offline
            .get()
            .map(|o| o.cache.downloads())
            .unwrap_or_default()
    }

    /// The finished cached file for a track id (`track/..`), or `None` when it
    /// is not whole on the phone. Counts as a play for eviction.
    pub fn local_path(&self, track_id: &str) -> Option<PathBuf> {
        self.offline.get()?.cache.local_path(track_id)
    }

    /// The tracks after `track_id` in the album or mix it was last listed in,
    /// in play order. Empty when unknown (e.g. it came from a search).
    pub fn play_queue(&self, track_id: &str) -> Vec<String> {
        self.queues
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .after(track_id)
    }

    /// Download `ids` in order in the background (the first should be the
    /// track being played). Replaces the previous request. Never blocks.
    /// Returns how many are not yet cached and will be fetched.
    pub fn prefetch(&self, ids: &[String]) -> usize {
        match self.offline.get() {
            Some(o) => o.downloader.prefetch(ids),
            None => 0,
        }
    }

    /// [`Library::prefetch`] of `track_id` followed by its [`Library::play_queue`].
    pub fn prefetch_from(&self, track_id: &str) -> usize {
        let mut ids = vec![track_id.to_owned()];
        ids.extend(self.play_queue(track_id));
        self.prefetch(&ids)
    }

    /// Keep every track of an album or mix on the phone, never evicted, and
    /// download the missing ones. Returns the number of tracks pinned. Needs
    /// the listing (from the server, or the saved one when offline).
    pub fn pin(&self, container_id: &str) -> Result<usize, ContentError> {
        let id = NodeId::parse(container_id)?;
        if !is_track_list(id) {
            return Err(ContentError::Cache {
                op: format!("pin {container_id}"),
                why: "only an album or a mix can be pinned".into(),
            });
        }
        let o = self.offline.get().ok_or_else(|| ContentError::Cache {
            op: format!("pin {container_id}"),
            why: "the cache is not enabled".into(),
        })?;
        let fetched = if self.online.load(Ordering::SeqCst) {
            self.nodes_or_sign_in(Op::Children(id))
        } else {
            Err(ContentError::Cache {
                op: format!("pin {container_id}"),
                why: "offline".into(),
            })
        };
        let playable = |nodes: Vec<Node>| -> Vec<String> {
            nodes
                .into_iter()
                .filter(|n| n.playable && is_track_id(&n.id))
                .map(|n| n.id)
                .collect()
        };
        let tracks = match fetched {
            Ok(nodes) => {
                self.note_listing(container_id, id, &nodes);
                playable(nodes)
            }
            Err(e) => match o.cache.load_listing(container_id) {
                Some(rows) => rows
                    .into_iter()
                    .filter(|r| r.playable && is_track_id(&r.id))
                    .map(|r| r.id)
                    .collect(),
                None => return Err(e),
            },
        };
        o.cache.pin(container_id, &tracks);
        o.downloader.enqueue(&tracks);
        Ok(tracks.len())
    }

    /// Release a pin; its tracks become ordinary, evictable cache entries.
    pub fn unpin(&self, container_id: &str) {
        if let Some(o) = self.offline.get() {
            o.cache.unpin(container_id);
            // Playback work deferred behind that pin waits out its park
            // unless the worker looks again.
            o.downloader.wake();
            log::info!("cache unpin: container released, downloader woken");
        }
    }

    /// Whether the phone has a network, from the platform's callback. Offline
    /// pauses downloads and makes browsing answer from saved listings at once
    /// instead of waiting for a timeout.
    pub fn set_online(&self, online: bool) {
        self.network_up.store(online, Ordering::SeqCst);
        self.network_known.store(true, Ordering::SeqCst);
        self.apply_online();
        self.resume_pins_when_known();
    }

    /// Whether browsing and downloads may use the server now: the network
    /// is up and the debug switch is off.
    pub fn is_online(&self) -> bool {
        self.online.load(Ordering::SeqCst)
    }

    /// Debug: refuse every server connection (websocket, listings,
    /// downloads) as if the server were unreachable, and go offline. Off
    /// restores what the network callback last said.
    pub fn debug_offline(&self, on: bool) {
        super::fault::set_unreachable(on);
        self.apply_online();
        log::info!("debug offline {}", if on { "on" } else { "off" });
    }

    /// Queue the pins a restart left unfinished, once the cache is on and the
    /// platform has said whether the network is up: before that, the default
    /// "online" would let them start fetching while offline.
    fn resume_pins_when_known(&self) {
        let Some(o) = self.offline.get() else {
            return;
        };
        if self.network_known.load(Ordering::SeqCst)
            && self.outside_ready.load(Ordering::SeqCst)
            && !self.pins_resumed.swap(true, Ordering::SeqCst)
        {
            o.downloader.resume_pins();
        }
    }

    fn apply_online(&self) {
        let online = self.network_up.load(Ordering::SeqCst) && !super::fault::unreachable();
        let was = self.online.swap(online, Ordering::SeqCst);
        if online && !was {
            self.send_offline_progress();
        }
        if let Some(o) = self.offline.get() {
            o.downloader.set_online(online);
        }
    }

    /// Asks the worker to send what was played offline, without waiting: the
    /// phone just came back online. Nothing is asked for when nothing waits.
    fn send_offline_progress(&self) {
        if self.shared.pending.read().is_empty() {
            return;
        }
        #[cfg(test)]
        tests::FLUSH_ASKED.with(|n| n.set(n.get() + 1));
        let (reply, _) = mpsc::channel();
        if self
            .tx
            .send(Cmd {
                op: Op::FlushProgress,
                reply,
            })
            .is_err()
        {
            log::warn!("offline progress not sent: the worker is gone");
        }
    }

    fn nodes_or_sign_in(&self, op: Op) -> Result<Vec<Node>, ContentError> {
        let (tx, rx) = mpsc::channel();
        let name = op.name();
        self.tx
            .send(Cmd { op, reply: tx })
            .map_err(|_| ContentError::WorkerGone)?;
        match self.wait(&name, &rx) {
            Ok(Out::Nodes(n) | Out::Ranked(n, _)) => Ok(n),
            Ok(_) => Err(ContentError::WorkerGone),
            Err(ContentError::NeedsSignIn) => self.sign_in_rows(),
            Err(other) => Err(other),
        }
    }

    fn call(&self, op: Op) -> Result<Out, ContentError> {
        let (tx, rx) = mpsc::channel();
        let name = op.name();
        self.tx
            .send(Cmd { op, reply: tx })
            .map_err(|_| ContentError::WorkerGone)?;
        self.wait(&name, &rx)
    }

    fn wait(
        &self,
        name: &str,
        rx: &mpsc::Receiver<Result<Out, ContentError>>,
    ) -> Result<Out, ContentError> {
        wait_reply(&self.timeouts, name, rx)
    }

    /// The sign-in row, once a code exists.
    fn sign_in_rows(&self) -> Result<Vec<Node>, ContentError> {
        let g = self.shared.lock();
        let (g, _) = self
            .shared
            .changed
            .wait_timeout_while(g, self.timeouts.code, |i| i.auth == AuthState::SignedOut)
            .unwrap_or_else(PoisonError::into_inner);
        match &g.auth {
            AuthState::Pending { code } => Ok(vec![Node::sign_in(code)]),
            // Approved while we waited: the caller asks again.
            AuthState::SignedIn => Ok(Vec::new()),
            AuthState::SignedOut => Err(ContentError::NoCode {
                server: self.server.clone(),
                last: g.last_error.clone(),
            }),
        }
    }
}

/// A live connection, its media token, and the device token it was
/// opened with: a refusal on it ends that token, never whichever one is on
/// file by then. Every link is made with its token ([`Link::new`]).
#[derive(Clone)]
struct Link {
    cat: NativeCatalogue,
    media: MediaToken,
    token: String,
}

impl Link {
    fn new(cat: NativeCatalogue, media: MediaToken, token: String) -> Self {
        Self { cat, media, token }
    }
}

enum Event {
    Code(String),
    Failed(String),
    Approved {
        bootstrap: bootstrap::Client,
        closed: Closed,
        session: session::Client,
        token: String,
    },
}

/// One connection's offline-progress sync: learns who is signed in, then
/// sends the places played offline (ADR-0167).
struct ProgressSync {
    cat: NativeCatalogue,
    handle: tokio::task::JoinHandle<()>,
    state: Rc<SyncState>,
}

#[derive(Default)]
struct SyncState {
    /// The user was learned and the queue sent through: a later command on
    /// this connection starts nothing.
    done: Cell<bool>,
    /// A send was asked for while this one ran: it sends once more.
    again: Cell<bool>,
}

impl Drop for ProgressSync {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

struct Worker {
    base: String,
    token_path: PathBuf,
    shared: Arc<Shared>,
    link: Option<Link>,
    /// The device token the offline queue's owner belongs to: a link on any
    /// other token (another account's sign-in) makes the owner unknown until
    /// it is learned on that link, so a play is never filed under the
    /// previous account (ADR-0167).
    owner_token: Option<String>,
    /// The offline-progress sync on the current connection. It runs beside
    /// the commands, never inside one's time limit.
    sync: Option<ProgressSync>,
    /// The QuickConnect poller, while one runs.
    qc: Option<tokio::task::JoinHandle<()>>,
    /// Names the current poller. Its events carry it, so one queued before a
    /// sign-out or reload (which an abort cannot recall) is ignored.
    qc_gen: u64,
    /// Set by the poller once it has queued its approval, so a command that
    /// runs before the worker consumes it does not start a poller over it.
    qc_approved: Arc<AtomicBool>,
    /// The fingerprint of the token a sign-out left neither removed nor
    /// marked ([`token::Ended::Unsafe`]), kept for the next sign-out: with
    /// no link and no file it cannot name that token itself. Cleared once an
    /// end is safe.
    sign_out_retry: Option<String>,
    limit: Duration,
}

/// Reports what a sign-out (`at`: the user's, or the server's refusal)
/// left on disk. The worker has signed out in memory either way; a removal
/// the folder could not make durable may come back after a crash, so it is
/// said, with the same verdict the phone uses.
/// Logs what ending the session did to the token file. Err only when
/// nothing on disk keeps the token from resuming after a restart.
fn note_forgotten(at: &str, ended: token::Ended) -> Result<(), String> {
    match ended {
        token::Ended::Forgotten(token::Forgotten::Durable) | token::Ended::Changed => {
            log::info!("pharos: token forget verdict=signed_out at={at}");
        }
        token::Ended::Forgotten(token::Forgotten::NotDurable(why)) => {
            log::warn!("pharos: token forget verdict=signed_out_not_durable at={at} reason={why}")
        }
        token::Ended::Marked(why) => log::warn!(
            "pharos: token forget verdict=marked_revoked at={at} reason=token_not_removed error={why}"
        ),
        token::Ended::Unsafe {
            removal, marker, ..
        } => {
            log::warn!(
                "pharos: token forget verdict=restart_unsafe at={at} removal_error={removal} marker_error={marker}"
            );
            return Err(format!(
                "signed out, but the token could not be removed ({removal}) or marked revoked ({marker})"
            ));
        }
    }
    Ok(())
}

/// The sync [`Worker::start_sync`] runs: failures are logged, never
/// returned, and every record not answered waits for the next connection.
async fn sync_offline_progress(cat: NativeCatalogue, shared: Arc<Shared>, state: Rc<SyncState>) {
    loop {
        let user = match cat.user_id().await {
            Ok(u) => u,
            Err(e) => {
                log::warn!("offline progress: user unknown: {}", e.redacted());
                return;
            }
        };
        shared.pending.set_user(Some(&user));
        let sent = offline_queue::flush(&shared.pending, &user, |id, p| {
            cat.record_progress(id, p.position_ms, p.finished, p.at_ms, p.record_id())
        })
        .await;
        if sent != offline_queue::Flushed::default() {
            log::info!(
                "offline progress sent: done={} refused={} kept={}",
                sent.done,
                sent.refused,
                sent.kept
            );
        }
        if !state.again.take() {
            break;
        }
    }
    state.done.set(true);
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

impl Worker {
    fn run_thread(
        self,
        rx: tokio::sync::mpsc::UnboundedReceiver<Cmd>,
        ready: mpsc::Sender<Result<(), ContentError>>,
    ) {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                let _ = ready.send(Err(ContentError::Rpc {
                    op: "start the content runtime".into(),
                    why: e.to_string(),
                }));
                return;
            }
        };
        let _ = ready.send(Ok(()));
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, self.run(rx));
    }

    async fn run(mut self, mut rx: tokio::sync::mpsc::UnboundedReceiver<Cmd>) {
        let (events_tx, mut events) = unbounded_channel::<(u64, Event)>();
        loop {
            tokio::select! {
                cmd = rx.recv() => {
                    let Some(Cmd { op, reply }) = cmd else { break };
                    let name = op.name();
                    let progress = matches!(op, Op::Progress(..));
                    if progress {
                        self.shared.progress_queued.store(false, Ordering::SeqCst);
                    }
                    let result = match tokio::time::timeout(self.limit, self.execute(&op, &events_tx)).await {
                        Ok(r) => r,
                        Err(_) => Err(ContentError::Timeout { op: name.clone(), secs: self.limit.as_secs() }),
                    };
                    match &result {
                        Ok(_) if progress => log::info!("car {name}: outcome=ok"),
                        Ok(_) => {}
                        Err(e) if progress => log::warn!("car {name}: outcome=failed: {}", e.redacted()),
                        Err(e) => log::warn!("{name}: {}", e.redacted()),
                    }
                    let _ = reply.send(result);
                }
                Some((gen, ev)) = events.recv() => self.on_event_if_current(gen, ev).await,
            }
        }
    }

    /// Apply an event from the poller named `gen`, unless it has been disowned.
    async fn on_event_if_current(&mut self, gen: u64, ev: Event) {
        if gen == self.qc_gen {
            self.on_event(ev).await;
        } else {
            log::info!(
                "quickconnect event from poller {gen} ignored; current is {}",
                self.qc_gen
            );
        }
    }

    async fn on_event(&mut self, ev: Event) {
        match ev {
            Event::Code(code) => self.shared.set_auth(AuthState::Pending { code }),
            Event::Failed(why) => self.shared.set_error(why),
            Event::Approved {
                bootstrap,
                closed,
                session,
                token,
            } => {
                self.qc = None;
                self.qc_approved.store(false, Ordering::SeqCst);
                match token::store(&self.token_path, &token) {
                    Ok(()) => {}
                    // The file may hold the token, but this process has not
                    // taken it up (fence, hooks): the sign-in stops here.
                    Err(e) if token::is_store_incomplete(&e) || token::is_store_refused(&e) => {
                        let reason = if token::is_store_refused(&e) {
                            "token_store_refused"
                        } else {
                            "token_store_incomplete"
                        };
                        log::warn!(
                            "quickconnect sign-in verdict=stopped reason={reason} auth=signed_out error={}",
                            e.redacted()
                        );
                        // The approved code is consumed: a Pending row
                        // left showing it would offer a code no poller
                        // serves. The next browse waits for a new one.
                        self.shared.set_auth(AuthState::SignedOut);
                        self.shared.set_error(e.redacted());
                        return;
                    }
                    Err(e) => log::warn!(
                        "device token not kept, signing in again next start: {}",
                        e.redacted()
                    ),
                }
                let cat = NativeCatalogue::new(bootstrap, closed, &session);
                match cat.media_token().await {
                    // A sign-out may have fenced the token while the media
                    // token was out: the link is not published.
                    Ok(_) if self.fenced_after(&token, "quickconnect") => {}
                    Ok(media) => {
                        self.owner_for(&token, "quickconnect");
                        let link = Link::new(cat, media, token);
                        // The new account's user is learned now, not at the
                        // next command, so an offline play is filed under it.
                        self.start_sync(&link, false);
                        self.link = Some(link);
                        self.shared.set_auth(AuthState::SignedIn);
                    }
                    Err(e) => {
                        log::warn!("signed in but no media token: {}", e.redacted());
                        self.shared.set_error(e.redacted());
                    }
                }
            }
        }
    }

    /// Run `op`, reconnecting once if the socket had closed under it.
    async fn execute(
        &mut self,
        op: &Op,
        events: &UnboundedSender<(u64, Event)>,
    ) -> Result<Out, ContentError> {
        if matches!(op, Op::SignOut) {
            self.link = None;
            self.forget_owner("sign_out");
            self.stop_sign_in();
            let ended = self.end_session("sign_out", None);
            self.shared.set_auth(AuthState::SignedOut);
            return ended
                .map(|()| Out::Done)
                .map_err(|why| ContentError::TokenFile {
                    path: self.token_path.clone(),
                    why,
                });
        }
        if matches!(op, Op::Reload) {
            return self.reload(events).await;
        }
        if matches!(op, Op::StaySignedOut) {
            // Queued behind other work: a sign-in may have stored a newer
            // token since the sign-out asked. Its store replaced the fence,
            // so its token is not refused: that session and its sign-in
            // stay. Only the token the sign-out fenced is dropped.
            let fence = token::fence(&self.token_path);
            let newer = match &self.link {
                Some(l) => !fence.refuses(&l.token),
                // A read that fails is not an absent token: it is the
                // lookup failing, handled as for a dropped link below.
                None => match self.load_token() {
                    Ok(t) => t.is_some(),
                    Err(e) => {
                        let polling = self.stop_sign_in();
                        self.shared.set_auth(AuthState::SignedOut);
                        log::warn!(
                            "credentials stay signed out: verdict=signed_out reason=token_lookup_failed linked=false quickconnect_stopped={polling} error={}",
                            e.redacted()
                        );
                        return Err(e);
                    }
                },
            };
            if newer {
                log::info!(
                    "credentials stay signed out: verdict=kept reason=newer_sign_in linked={}",
                    self.link.is_some()
                );
                return Ok(Out::Done);
            }
            let dropped = self.link.take().is_some();
            // The fenced link is gone. A token on file the fence does not
            // refuse (a sign-in that stored one since) resumes, as a reload
            // would: the service is not signed out over a usable token.
            // A lookup that fails leaves no link and no token to resume:
            // the service is signed out, said so, and the error returned.
            let stored = if dropped {
                match self.load_token() {
                    Ok(t) => t.is_some(),
                    Err(e) => {
                        let polling = self.stop_sign_in();
                        self.shared.set_auth(AuthState::SignedOut);
                        log::warn!(
                            "credentials stay signed out: verdict=signed_out reason=token_lookup_failed quickconnect_stopped={polling} error={}",
                            e.redacted()
                        );
                        return Err(e);
                    }
                }
            } else {
                false
            };
            if stored {
                let result = self.link(events).await.map(|_| Out::Done);
                log::info!(
                    "credentials stay signed out: verdict=resumed_stored reason=fenced_link_dropped outcome={}",
                    match &result {
                        Ok(_) => "signed_in",
                        Err(e) => e.label(),
                    }
                );
                return result;
            }
            let polling = self.stop_sign_in();
            self.shared.set_auth(AuthState::SignedOut);
            log::warn!(
                "credentials stay signed out: verdict=fenced reason=token_neither_removed_nor_marked quickconnect_stopped={polling}"
            );
            return Ok(Out::Done);
        }
        let mut last = None;
        for attempt in 0..2 {
            let link = self.link(events).await?;
            self.start_sync(&link, matches!(op, Op::FlushProgress));
            let urls = Urls::new(&self.base, &link.media.token);
            let r = match op {
                Op::Children(id) => tree::children(&link.cat, &urls, *id).await.map(Out::Nodes),
                Op::Node(id) => tree::node(&link.cat, &urls, *id).await.map(Out::One),
                Op::Book(a) => tree::book(&link.cat, &urls, *a).await.map(Out::Book),
                Op::Progress(id, at, p) => tree::progress(&link.cat, *id, *at, *p)
                    .await
                    .map(|()| Out::Done),
                Op::Search(q) => tree::search(&link.cat, &urls, q)
                    .await
                    .map(|(n, r)| Out::Ranked(n, r)),
                Op::FlushProgress | Op::SignOut | Op::Reload | Op::StaySignedOut => Ok(Out::Done),
            };
            match r {
                Err(e) if e.is_revoked() => {
                    log::warn!("{}: device token revoked; starting QuickConnect", op.name());
                    return Err(self.revoked(events, Some(link.token.clone())));
                }
                Err(e @ ContentError::Closed { .. }) => {
                    log::warn!("{} (attempt {}): {e}; reconnecting", op.name(), attempt + 1);
                    self.link = None;
                    last = Some(e);
                }
                other => return other,
            }
        }
        Err(last.unwrap_or(ContentError::WorkerGone))
    }

    /// On a connection not seen before (or when `force`d): starts the sync
    /// that learns who is signed in, so a later offline play is attributed,
    /// and sends the places played offline (ADR-0167). It runs as its own
    /// task: the command that asked for the link goes on at once, and a slow
    /// replay never spends that command's time limit. A sync that failed to
    /// learn the user runs again on the next command; one asked for while it
    /// runs sends once more when it ends.
    fn start_sync(&mut self, link: &Link, force: bool) {
        if let Some(sync) = &self.sync {
            if sync.cat.same_connection(&link.cat) {
                if !sync.handle.is_finished() {
                    if force {
                        sync.state.again.set(true);
                    }
                    return;
                }
                if sync.state.done.get() && !force {
                    return;
                }
            }
        }
        let state = Rc::new(SyncState::default());
        let handle = tokio::task::spawn_local(sync_offline_progress(
            link.cat.clone(),
            self.shared.clone(),
            Rc::clone(&state),
        ));
        // Replacing the previous sync aborts it.
        self.sync = Some(ProgressSync {
            cat: link.cat.clone(),
            handle,
            state,
        });
    }

    /// The link about to be published is on `token`: when that is not the
    /// token the queue's owner was learned with, the owner is unknown until
    /// the sync learns it on this link. Records already queued keep the
    /// user they name.
    fn owner_for(&mut self, token: &str, at: &str) {
        if self.owner_token.as_deref() == Some(token) {
            return;
        }
        self.forget_owner(at);
        self.owner_token = Some(token.to_owned());
    }

    /// The session ended or its credentials changed: no offline play is
    /// attributed until a new link learns its user, and the sync for the old
    /// one stops.
    fn forget_owner(&mut self, at: &str) {
        let had = self.shared.pending.user().is_some();
        self.owner_token = None;
        self.sync = None;
        self.shared.pending.set_user(None);
        if had {
            log::info!("offline progress owner verdict=forgotten reason={at}");
        }
    }

    /// A live link: the open one (media token refreshed if near expiry), or
    /// one resumed from the stored device token. No token starts QuickConnect.
    async fn link(&mut self, events: &UnboundedSender<(u64, Event)>) -> Result<Link, ContentError> {
        if super::fault::unreachable() {
            self.link = None;
            return Err(ContentError::Connect {
                url: self.base.clone(),
                why: super::fault::WHY.into(),
            });
        }
        // An open link whose token has been fenced since is not reused: the
        // fence holds for every call, not just for the next token read. It
        // is dropped, and the stored token is looked up as for no link: a
        // usable replacement resumes, and none starts QuickConnect.
        let open = self.link.as_ref().map(|l| l.token.clone());
        if open.is_some_and(|t| self.fenced_after(&t, "open_link")) {
            log::info!("token link verdict=dropped reason=fenced next=stored_token");
        }
        if let Some(l) = self.link.as_mut() {
            if l.cat.is_closed() {
                log::info!("connection closed; reconnecting");
                self.link = None;
            } else {
                if l.media.expires_at_ms <= now_ms().saturating_add(TOKEN_REFRESH_MARGIN_MS) {
                    let seen = l.token.clone();
                    match l.cat.media_token().await {
                        Ok(m) => l.media = m,
                        Err(e) if e.is_revoked() => {
                            log::warn!(
                                "media token refresh refused ({}); starting QuickConnect",
                                e.redacted()
                            );
                            return Err(self.revoked(events, Some(seen)));
                        }
                        Err(e) => return Err(e),
                    }
                }
                // A sign-out may have fenced the token while a refresh was
                // out: the link is not handed on. As at the entry check, the
                // stored token is looked up instead: a usable replacement
                // resumes, and none starts QuickConnect.
                let link = l.clone();
                if !self.fenced_after(&link.token, "refresh") {
                    return Ok(link);
                }
            }
        }
        // At most twice: a fence that lands while the resume is out sends
        // it back to the token file once, where the fenced token reads as
        // none.
        for _ in 0..2 {
            let Some(device_token) = self.load_token()? else {
                self.start_sign_in(events);
                return Err(ContentError::NeedsSignIn);
            };
            if let Some(link) = self.resume_link(events, device_token).await? {
                return Ok(link);
            }
        }
        log::warn!("token link verdict=needs_sign_in reason=fenced_twice");
        self.start_sign_in(events);
        Err(ContentError::NeedsSignIn)
    }

    /// Resumes a session from `device_token` and opens a link on it.
    /// `None` when a sign-out fenced the token while the resume was out.
    async fn resume_link(
        &mut self,
        events: &UnboundedSender<(u64, Event)>,
        device_token: String,
    ) -> Result<Option<Link>, ContentError> {
        #[cfg(test)]
        tests::RESUMED_WITH.with(|r| r.borrow_mut().push(device_token.clone()));
        // A test stands in for the server's side of a successful resume: it
        // supplies the link only; the adoption below is the production one.
        #[cfg(test)]
        let seam = tests::RESUME_LINK.with(|r| r.borrow_mut().take());
        #[cfg(not(test))]
        let seam = None;
        let link = match seam {
            Some(link) => link,
            None => self.open_resumed(events, &device_token).await?,
        };
        Ok(self.adopt_resumed(link, &device_token))
    }

    /// The server's side of a resume: opens the connection, resumes the
    /// session and gets its media token, as a link.
    async fn open_resumed(
        &mut self,
        events: &UnboundedSender<(u64, Event)>,
        device_token: &str,
    ) -> Result<Link, ContentError> {
        let device_token = device_token.to_owned();
        let (bootstrap, closed) = net::open(&self.base).await?;
        let session = match net::resume(&bootstrap, &closed, &device_token).await {
            Ok(s) => s,
            Err(e) if e.is_revoked() => {
                log::warn!(
                    "stored device token refused ({}); starting QuickConnect",
                    e.redacted()
                );
                return Err(self.revoked(events, Some(device_token)));
            }
            Err(e) => {
                self.shared.set_error(e.redacted());
                return Err(e);
            }
        };
        let cat = NativeCatalogue::new(bootstrap, closed, &session);
        let media = match cat.media_token().await {
            Ok(m) => m,
            Err(e) if e.is_revoked() => {
                log::warn!(
                    "media token refused ({}); starting QuickConnect",
                    e.redacted()
                );
                return Err(self.revoked(events, Some(device_token)));
            }
            Err(e) => return Err(e),
        };
        Ok(Link::new(cat, media, device_token))
    }

    /// Takes up a resumed `link`: none when a sign-out fenced the token while
    /// the resume was out. Otherwise it is the link, the QuickConnect
    /// poller is disowned and `SignedIn` is reported.
    fn adopt_resumed(&mut self, link: Link, device_token: &str) -> Option<Link> {
        if self.fenced_after(device_token, "resume") {
            return None;
        }
        self.owner_for(device_token, "resume");
        self.link = Some(link.clone());
        self.signed_in_by_resume();
        Some(link)
    }

    /// A stored session resumed: the sign-in this process was offering is
    /// moot. Its poller is stopped and what it already queued is disowned
    /// before `SignedIn` is reported, so a stale event cannot change the
    /// live session.
    fn signed_in_by_resume(&mut self) {
        let polling = self.stop_sign_in();
        if polling {
            log::info!("quickconnect stopped: reason=stored_session_resumed");
        }
        self.shared.set_auth(AuthState::SignedIn);
    }

    /// Drop the connection and any QuickConnect, then resume from the token
    /// file as it is now: another part of the app signed in or out.
    async fn reload(
        &mut self,
        events: &UnboundedSender<(u64, Event)>,
    ) -> Result<Out, ContentError> {
        self.link = None;
        let polling = self.stop_sign_in();
        let token = self.load_token()?.is_some();
        let (verdict, result) = if token {
            match self.link(events).await {
                Ok(link) => {
                    self.start_sync(&link, false);
                    ("signed_in", Ok(Out::Done))
                }
                Err(e) => ("failed", Err(e)),
            }
        } else {
            self.shared.set_auth(AuthState::SignedOut);
            ("signed_out", Ok(Out::Done))
        };
        let reason = match &result {
            Err(e) => e.label(),
            Ok(_) if token => "token_file_present",
            Ok(_) => "no_token_file",
        };
        log::info!(
            "credentials reloaded: verdict={verdict} reason={reason} quickconnect_stopped={polling}"
        );
        result
    }

    /// Abort the QuickConnect poller and disown whatever it already queued.
    /// True when one was running.
    fn stop_sign_in(&mut self) -> bool {
        self.qc_gen = self.qc_gen.wrapping_add(1);
        self.qc_approved = Arc::default();
        self.qc.take().inspect(|h| h.abort()).is_some()
    }

    /// The device token on file, behind the in-process fence
    /// ([`token::Fence`]): the fenced token reads as none. A read never
    /// lifts the fence; only a store of another token replaces it, in the
    /// same hold of the file's lock ([`token::store`]).
    fn load_token(&mut self) -> Result<Option<String>, ContentError> {
        token::load(&self.token_path)
    }

    /// Whether `token` is fenced now, checked again after a network await
    /// (`at`): a fenced one drops the link and signs the service out.
    fn fenced_after(&mut self, token: &str, at: &str) -> bool {
        let fence = token::fence(&self.token_path);
        if !fence.refuses(token) {
            return false;
        }
        log::warn!(
            "token read verdict=refused reason=service_fence at={at} fence={}",
            fence.label()
        );
        self.link = None;
        self.shared.set_auth(AuthState::SignedOut);
        true
    }

    /// Ends the session's token on file (`at`: the user's sign-out or the
    /// server's refusal): only while it is still `seen` when one is named
    /// (a refusal ends the token it was sent with; a replacement stays),
    /// any token with `None` (a sign-out). One that could be neither
    /// removed nor marked is fenced in this process, so nothing here
    /// resumes from it.
    fn end_session(&mut self, at: &str, seen: Option<&str>) -> Result<(), String> {
        #[cfg(test)]
        if let Some(hook) = tests::BEFORE_END_SESSION.with(|h| h.borrow_mut().take()) {
            hook();
        }
        // An `Unsafe` end fences the token it targeted (every token, when
        // it could not name one) inside `end_session`, under the file's
        // lock: no store lands between the operation and its fence.
        let retained = if seen.is_none() {
            self.sign_out_retry.clone()
        } else {
            None
        };
        let ended = token::end_session_retrying(&self.token_path, seen, None, retained.as_deref());
        // A sign-out that is still unsafe is retried with its target; any
        // other end clears it.
        if seen.is_none() {
            self.sign_out_retry = match &ended {
                token::Ended::Unsafe {
                    target: Some(fp), ..
                } => Some(fp.clone()),
                token::Ended::Unsafe { target: None, .. } => retained.clone(),
                _ => None,
            };
        }
        if let token::Ended::Unsafe { target, .. } = &ended {
            log::warn!(
                "token fence verdict={} reason=token_neither_removed_nor_marked at={at}",
                token::Fence::for_target(target.as_deref()).label()
            );
        }
        note_forgotten(at, ended)
    }

    /// The server refused our credentials: forget them, drop the link and
    /// start QuickConnect.
    fn revoked(
        &mut self,
        events: &UnboundedSender<(u64, Event)>,
        seen: Option<String>,
    ) -> ContentError {
        self.link = None;
        self.forget_owner("revoked");
        match seen.as_deref() {
            Some(seen) => {
                let _ = self.end_session("revoked", Some(seen));
            }
            // No token named: whatever is on file may be a replacement, so
            // nothing on disk is removed or marked.
            None => log::warn!("token forget verdict=kept reason=revoked_session_token_unknown"),
        }
        self.shared.set_auth(AuthState::SignedOut);
        self.start_sign_in(events);
        ContentError::NeedsSignIn
    }

    fn start_sign_in(&mut self, events: &UnboundedSender<(u64, Event)>) {
        if self.qc.as_ref().is_some_and(|h| !h.is_finished())
            || self.qc_approved.load(Ordering::SeqCst)
        {
            return;
        }
        self.qc_gen = self.qc_gen.wrapping_add(1);
        self.qc_approved = Arc::default();
        self.qc = Some(tokio::task::spawn_local(quick_connect(
            self.base.clone(),
            self.qc_gen,
            self.qc_approved.clone(),
            events.clone(),
        )));
    }
}

/// Mint a code, report it, and poll until someone approves it. Reconnect and
/// re-mint decisions are `tv_auth`'s (see its module comment for why).
async fn quick_connect(
    base: String,
    gen: u64,
    approved: Arc<AtomicBool>,
    events: UnboundedSender<(u64, Event)>,
) {
    let mut qc = QuickConnect::new();
    let mut link: Option<(bootstrap::Client, Closed)> = None;
    loop {
        if link.as_ref().is_some_and(|(_, closed)| closed.get()) {
            link = None;
        }
        let (client, closed) = match &link {
            Some(l) => l.clone(),
            None => match net::open(&base).await {
                Ok(l) => {
                    link = Some(l.clone());
                    l
                }
                Err(e) => {
                    let wait = qc.retry_delay();
                    log::warn!("{}; retrying in {wait:?}", e.redacted());
                    let _ = events.send((gen, Event::Failed(e.redacted())));
                    tokio::time::sleep(wait).await;
                    continue;
                }
            },
        };
        if qc.secret().is_none() {
            match net::quick_connect_initiate(&client, &closed).await {
                Ok((code, secret)) => {
                    log::info!("quickconnect code: {code}");
                    let _ = events.send((gen, Event::Code(code)));
                    qc.on_minted(secret);
                }
                Err(e) => {
                    let wait = qc.retry_delay();
                    log::warn!("{}; retrying in {wait:?}", e.redacted());
                    let _ = events.send((gen, Event::Failed(e.redacted())));
                    tokio::time::sleep(wait).await;
                    continue;
                }
            }
        }
        let Some(current) = qc.secret().map(str::to_owned) else {
            continue;
        };
        let polled = net::quick_connect_poll(&client, &closed, &current).await;
        match qc.on_poll(&polled) {
            Action::Finish => {
                if let Polled::Approved((session, token)) = polled {
                    approved.store(true, Ordering::SeqCst);
                    let _ = events.send((
                        gen,
                        Event::Approved {
                            bootstrap: client,
                            closed,
                            session,
                            token,
                        },
                    ));
                    return;
                }
                log::warn!("quickconnect: finished without an approval; polling again");
                tokio::time::sleep(tv_auth::POLL_INTERVAL).await;
            }
            Action::PollAfter(wait) => {
                if let Polled::Failed(e) = &polled {
                    log::warn!("quickconnect poll: {e}");
                    let _ = events.send((gen, Event::Failed(e.clone())));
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::testdir::TmpDir;

    thread_local! {
        /// Runs once in `end_session` before the token file is ended.
        pub(super) static BEFORE_END_SESSION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            std::cell::RefCell::new(None);
        /// The device token each resume was sent with, in order.
        pub(super) static RESUMED_WITH: std::cell::RefCell<Vec<String>> =
            const { std::cell::RefCell::new(Vec::new()) };
        /// The link a resume yields instead of asking the server.
        /// How many times the library asked its worker to send offline
        /// progress (counted on the calling thread).
        pub(super) static FLUSH_ASKED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        pub(super) static RESUME_LINK: std::cell::RefCell<Option<super::Link>> =
            const { std::cell::RefCell::new(None) };
    }

    fn dead_server() -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    }

    fn quick() -> Timeouts {
        Timeouts {
            command: Duration::from_secs(3),
            code: Duration::from_millis(800),
        }
    }

    /// With nothing listening, the browse says which URL it could not reach
    /// instead of hanging, and the car is not left without an answer.
    #[test]
    fn an_unreachable_server_is_named_in_the_error() {
        let base = dead_server();
        let path = std::env::temp_dir().join(format!("pharos-auto-lib-{}", std::process::id()));
        let lib = Library::connect_with(&base, &path, quick()).unwrap();
        let e = lib.children("root").expect_err("nothing is listening");
        let text = e.to_string();
        assert!(matches!(e, ContentError::NoCode { .. }), "{text}");
        assert!(text.contains(&base), "{text}");
        assert!(text.ends_with(": connect"), "the reason is a class: {text}");
        assert_eq!(lib.auth_state(), AuthState::SignedOut);
    }

    /// A test's own folder, removed when the guard drops: bind it first in
    /// the test, so it outlives the library and its workers.
    fn test_root(name: &str) -> TmpDir {
        TmpDir::new(&format!("lib-{name}"))
    }

    /// A library with its token and its cache under `root`; the cache's
    /// folder comes back with it.
    fn offline_lib(root: &Path) -> (Library, PathBuf) {
        let base = dead_server();
        let lib = Library::connect_with(&base, &root.join("token"), quick()).unwrap();
        let dir = root.join("cache");
        lib.enable_cache(&dir, 1 << 20).unwrap();
        (lib, dir)
    }

    #[test]
    fn a_network_loss_while_the_cache_starts_still_reaches_the_downloader() {
        let base = dead_server();
        let root = test_root("race");
        let tok = root.join("token");
        let lib = Library::connect_with(&base, &tok, quick()).unwrap();
        lib.enable_cache_with(
            &root.join("cache"),
            1 << 20,
            || lib.set_online(false),
            || {},
            || {},
        )
        .unwrap();
        assert!(!lib.is_online());
        assert!(!lib.offline.get().unwrap().downloader.is_online());
    }

    #[test]
    fn a_set_cache_cap_survives_a_restart() {
        let root = test_root("cap");
        let (lib, dir) = offline_lib(&root);
        assert_eq!(
            lib.cache_cap(),
            Some(1 << 20),
            "the default with nothing saved"
        );
        lib.set_cache_cap(4096).unwrap();
        assert_eq!(lib.cache_cap(), Some(4096));
        drop(lib);
        let lib2 = Library::connect_with(&dead_server(), &dir.join("token"), quick()).unwrap();
        lib2.enable_cache(&dir, 1 << 20).unwrap();
        assert_eq!(
            lib2.cache_cap(),
            Some(4096),
            "the saved cap beats the default"
        );
    }

    #[test]
    fn a_hook_for_other_downloads_reaches_the_cache_whenever_it_is_set() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook = |calls: &Arc<std::sync::atomic::AtomicUsize>| -> cache::OutsideUsed {
            let calls = calls.clone();
            Arc::new(move || {
                calls.fetch_add(1, Ordering::SeqCst);
                cache::OutsideBytes::default()
            })
        };
        // Set before the cache is enabled: applied when it is.
        let base = dead_server();
        let root = test_root("outside-before");
        let tok = root.join("token");
        let lib = Library::connect_with(&base, &tok, quick()).unwrap();
        lib.set_outside_used(hook(&calls));
        assert_eq!(calls.load(Ordering::SeqCst), 0, "no cache to tell yet");
        lib.enable_cache(&root.join("cache"), 1 << 20).unwrap();
        let after_enable = calls.load(Ordering::SeqCst);
        assert!(after_enable > 0, "the cache was told when it came up");
        // Set after: applied at once.
        lib.set_outside_used(hook(&calls));
        assert!(calls.load(Ordering::SeqCst) > after_enable);
    }

    /// A hook set while the cache is being enabled must be the one the cache
    /// keeps: the older hook, read before it, must not be applied over it.
    #[test]
    fn a_newer_outside_hook_is_not_overwritten_by_an_older_one_while_enabling() {
        let hook = |held: u64| -> cache::OutsideUsed {
            Arc::new(move || cache::OutsideBytes {
                held,
                ..cache::OutsideBytes::default()
            })
        };
        let root = test_root("outside-race");
        let tok = root.join("token");
        let lib = Arc::new(Library::connect_with(&dead_server(), &tok, quick()).unwrap());
        lib.set_outside_used(hook(1));
        let mut handle = None;
        lib.enable_cache_with(
            &root.join("cache"),
            1 << 20,
            || {},
            || {
                // The older hook is read; a newer one is set now. The test
                // goes on only once the setter is blocked at the outside
                // hook lock the enable holds (`lock_noting`), never on a
                // timer: without that hold the setter is applied at once,
                // and the enable then puts the older hook over it.
                let l = lib.clone();
                let setter = std::thread::spawn(move || l.set_outside_used(hook(2)));
                cache::tests::wait_until_blocked(setter.thread().id());
                handle = Some(setter);
            },
            || {},
        )
        .unwrap();
        handle.unwrap().join().unwrap();
        let held = lib.offline.get().unwrap().cache.outside_for_test().held;
        assert_eq!(held, 2, "the cache kept the older hook");
    }

    /// Restored pins do not queue between the cache being published and the
    /// outside-bytes hook being applied.
    #[test]
    fn restored_pins_wait_for_the_outside_hook() {
        let root = test_root("pins-wait");
        let tok = root.join("token");
        let lib = Library::connect_with(&dead_server(), &tok, quick()).unwrap();
        lib.set_outside_used(Arc::new(cache::OutsideBytes::default));
        let mid = std::cell::Cell::new(None);
        lib.enable_cache_with(
            &root.join("cache"),
            1 << 20,
            || {},
            || {},
            || {
                // The cache is published, the enable not yet finished.
                lib.set_online(true);
                mid.set(Some(lib.pins_resumed.load(Ordering::SeqCst)));
            },
        )
        .unwrap();
        assert_eq!(
            mid.get(),
            Some(false),
            "pins queued before the hook applied"
        );
        assert!(
            lib.pins_resumed.load(Ordering::SeqCst),
            "pins never resumed after"
        );
    }

    /// A `prefetch` that reaches the downloader the moment it is published
    /// is admitted against the pending outside hook, not the empty default:
    /// with a video folder of unknown size, its first admission asks the
    /// hook and is refused.
    #[test]
    fn a_prefetch_as_the_cache_comes_up_sees_the_pending_outside_hook() {
        let root = test_root("prefetch-gap");
        let tok = root.join("token");
        let lib = Library::connect_with(&dead_server(), &tok, quick()).unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = calls.clone();
        lib.set_outside_used(Arc::new(move || {
            c.fetch_add(1, Ordering::SeqCst);
            cache::OutsideBytes {
                unknown: true,
                ..cache::OutsideBytes::default()
            }
        }));
        let asked = std::cell::Cell::new(false);
        lib.enable_cache_with(
            &root.join("cache"),
            1 << 20,
            || {},
            || {},
            || {
                let before = calls.load(Ordering::SeqCst);
                assert_eq!(lib.prefetch(&["track/x".into()]), 1);
                let start = std::time::Instant::now();
                while calls.load(Ordering::SeqCst) == before
                    && start.elapsed() < Duration::from_secs(2)
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                asked.set(calls.load(Ordering::SeqCst) > before);
            },
        )
        .unwrap();
        assert!(
            asked.get(),
            "the prefetch was admitted without the pending hook"
        );
    }

    #[test]
    fn the_cache_is_enabled_only_once_it_is_up() {
        let root = test_root("enabled");
        let tok = root.join("token");
        let lib = Library::connect_with(&dead_server(), &tok, quick()).unwrap();
        assert!(!lib.cache_enabled());
        // A cache directory that cannot be made leaves it disabled.
        let file = root.join("notadir");
        std::fs::write(&file, b"x").unwrap();
        assert!(lib.enable_cache(&file.join("sub"), 1 << 20).is_err());
        assert!(!lib.cache_enabled());
        lib.enable_cache(&root.join("cache"), 1 << 20).unwrap();
        assert!(lib.cache_enabled());
    }

    #[test]
    fn enabling_the_cache_logs_where_its_cap_came_from() {
        crate::testlog::start();
        let root = test_root("cap-source");
        let (lib, dir) = offline_lib(&root);
        let has = |want: &str| crate::testlog::lines().iter().any(|l| l == want);
        assert!(
            has("cache cap bytes=1048576 source=default"),
            "{:?}",
            crate::testlog::lines()
        );
        lib.set_cache_cap(4096).unwrap();
        drop(lib);
        crate::testlog::start();
        let lib2 = Library::connect_with(&dead_server(), &dir.join("token"), quick()).unwrap();
        lib2.enable_cache(&dir, 1 << 20).unwrap();
        assert!(
            has("cache cap bytes=4096 source=saved"),
            "{:?}",
            crate::testlog::lines()
        );
    }

    #[test]
    fn reloading_with_no_token_file_signs_out_quietly() {
        let root = test_root("reload-none");
        let tok = root.join("device-token");
        let lib = Library::connect_with(&dead_server(), &tok, quick()).unwrap();
        lib.reload_credentials().unwrap();
        assert_eq!(lib.auth_state(), AuthState::SignedOut);
    }

    #[test]
    fn reloading_a_new_token_file_resumes_from_it_and_keeps_it() {
        let root = test_root("reload-token");
        let tok = root.join("device-token");
        let lib = Library::connect_with(&dead_server(), &tok, quick()).unwrap();
        token::store(&tok, "from-the-phone").unwrap();
        let e = lib.reload_credentials().unwrap_err();
        assert_eq!(e.label(), "connect", "it tried the server: {e}");
        assert_eq!(
            token::load(&tok).unwrap().as_deref(),
            Some("from-the-phone"),
            "an unreachable server is not a refusal"
        );
    }

    #[test]
    fn a_cap_needs_the_cache() {
        let root = test_root("nocap");
        let lib = Library::connect_with(&dead_server(), &root.join("t"), quick()).unwrap();
        assert!(lib.set_cache_cap(1).is_err());
        assert_eq!(lib.cache_cap(), None);
        assert_eq!(lib.offline_summary(), None);
        assert!(lib.downloads().is_empty());
    }

    #[test]
    fn the_offline_summary_reports_cap_use_and_the_guard() {
        let root = test_root("summary");
        let (lib, _dir) = offline_lib(&root);
        lib.set_cache_cap(4096).unwrap();
        let s = lib.offline_summary().unwrap();
        assert_eq!((s.cap_bytes, s.used_bytes), (4096, 0));
        assert_eq!(s.min_free_bytes, MIN_FREE_BYTES);
        assert!(s.free_bytes.is_some(), "the temp dir's filesystem reads");
        assert!(lib.downloads().is_empty());
    }

    fn track(n: u32) -> Node {
        Node {
            id: format!("track/{n}"),
            title: format!("T{n}"),
            subtitle: "A".into(),
            browsable: false,
            playable: true,
            art_url: None,
            stream_url: Some("https://h/x?api_key=SECRET".into()),
            duration_ms: 1000,
            album: String::new(),
            book: String::new(),
            position_ms: 0,
            group: String::new(),
        }
    }

    fn keep(lib: &Library, id: &str) {
        let c = &lib.offline.get().unwrap().cache;
        std::fs::write(c.part_path(id), b"audio").unwrap();
        c.commit(id, Some(5)).unwrap();
    }

    #[test]
    fn play_queue_is_the_rest_of_the_album_in_order() {
        let root = test_root("queue");
        let (lib, _) = offline_lib(&root);
        let album = NodeId::parse("album/7").unwrap();
        lib.note_listing("album/7", album, &[track(1), track(2), track(3)]);
        assert_eq!(lib.play_queue("track/1"), ["track/2", "track/3"]);
        assert_eq!(lib.play_queue("track/3"), Vec::<String>::new());
        assert_eq!(lib.play_queue("track/99"), Vec::<String>::new());
        // Recent is not a play queue: playing from it queues nothing.
        let recent = NodeId::parse("music/recent").unwrap();
        lib.note_listing("music/recent", recent, &[track(8), track(9)]);
        assert!(lib.play_queue("track/8").is_empty());
    }

    #[test]
    fn local_path_is_only_for_whole_cached_files() {
        let root = test_root("local");
        let (lib, _) = offline_lib(&root);
        assert_eq!(lib.local_path("track/1"), None);
        keep(&lib, "track/1");
        let p = lib.local_path("track/1").unwrap();
        assert_eq!(std::fs::read(p).unwrap(), b"audio");
    }

    #[test]
    fn without_the_cache_nothing_is_local_and_prefetch_is_a_no_op() {
        let lib = Library::connect_with(
            &dead_server(),
            &std::env::temp_dir().join("pharos-auto-lib-nocache"),
            quick(),
        )
        .unwrap();
        assert_eq!(lib.local_path("track/1"), None);
        assert_eq!(lib.prefetch(&["track/1".to_owned()]), 0);
        assert!(lib.pin("album/1").is_err());
    }

    /// Browsing an album with no signal lists the tracks that are on the
    /// phone, and those rows carry no URL (and so no token).
    #[test]
    fn an_unreachable_server_still_lists_the_cached_tracks_of_an_album() {
        let root = test_root("browse");
        let (lib, _) = offline_lib(&root);
        let album = NodeId::parse("album/7").unwrap();
        lib.note_listing("album/7", album, &[track(1), track(2), track(3)]);
        keep(&lib, "track/2");
        let nodes = lib.children("album/7").unwrap();
        let ids: Vec<&str> = nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, ["track/2"]);
        assert_eq!(nodes[0].stream_url, None);
        assert_eq!(nodes[0].title, "T2");
        // Folders are served as they were last seen.
        lib.note_listing(
            "music",
            NodeId::Music,
            &[Node::folder(NodeId::Albums, "Albums")],
        );
        assert_eq!(lib.children("music").unwrap()[0].id, "music/albums");
        // No snapshot: the original error stands.
        assert!(lib.children("album/8").is_err());
    }

    #[test]
    fn set_offline_answers_from_the_snapshot_without_waiting_for_the_network() {
        let root = test_root("flag");
        let (lib, _) = offline_lib(&root);
        let album = NodeId::parse("album/7").unwrap();
        lib.note_listing("album/7", album, &[track(1)]);
        keep(&lib, "track/1");
        lib.set_online(false);
        assert!(!lib.is_online());
        let t = std::time::Instant::now();
        assert_eq!(lib.children("album/7").unwrap().len(), 1);
        assert!(t.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn a_book_offline_plays_its_parts_on_the_phone_from_the_first() {
        let root = test_root("book");
        let (lib, _) = offline_lib(&root);
        let book = NodeId::parse("album/7").unwrap();
        let mut resume = track(9);
        resume.id = "album/7".into();
        lib.note_listing("album/7", book, &[resume, track(1), track(2), track(3)]);
        keep(&lib, "track/2");
        keep(&lib, "track/3");
        lib.set_online(false);
        let b = lib.book("album/7").unwrap();
        assert_eq!(
            b.parts.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(),
            ["track/2", "track/3"]
        );
        assert_eq!(b.start, 0);
        assert_eq!(
            lib.play_queue("track/2"),
            ["track/3"],
            "the row is not queued"
        );
        assert!(
            lib.book("album/8").is_err(),
            "nothing kept: the error stands"
        );
        assert!(lib.book("track/2").is_err(), "not a book");
    }

    #[test]
    fn progress_offline_is_queued_and_says_so() {
        let root = test_root("progress");
        let (lib, _) = offline_lib(&root);
        lib.shared.pending.set_user(Some("u1"));
        lib.set_online(false);
        crate::testlog::start();
        lib.progress("track/2", 61_000, tree::Progress::Paused)
            .unwrap();
        let lines = crate::testlog::lines();
        assert!(
            lines
                .iter()
                .any(|l| l.ends_with("paused 2 at_ms=61000: outcome=queued_offline")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("offline progress item=2 ") && l.ends_with("verdict=queued")),
            "{lines:?}"
        );
        // Kept in the file beside the token, read back by a new queue.
        let held = Store::in_dir(&root).read().for_user("u1");
        assert_eq!(held.len(), 1);
        assert_eq!((held[0].item.as_str(), held[0].position_ms), ("2", 61_000));
        assert!(!held[0].finished);
        assert!(held[0].at_ms > 0, "stamped with the device clock");
        lib.progress("track/2", 70_000, tree::Progress::Playing)
            .unwrap();
        let held = Store::in_dir(&root).read().for_user("u1");
        assert_eq!(held.len(), 1, "the newest per item");
        assert_eq!(held[0].position_ms, 70_000);
        // CR 5055264521: a part starting over reports 0 first; that must not
        // replace the place waiting to be sent.
        crate::testlog::start();
        lib.progress("track/2", 0, tree::Progress::Playing).unwrap();
        assert!(
            crate::testlog::lines()
                .iter()
                .any(|l| l.ends_with("playing 2 at_ms=0: outcome=skipped_offline_start")),
            "{:?}",
            crate::testlog::lines()
        );
        let held = Store::in_dir(&root).read().for_user("u1");
        assert_eq!(held[0].position_ms, 70_000, "the place waiting stays");
        assert!(
            lib.progress("album/7", 1, tree::Progress::Playing).is_err(),
            "only a track has a position"
        );
    }

    #[test]
    fn progress_offline_with_no_known_user_is_dropped_and_says_so() {
        let root = test_root("progress-nouser");
        let (lib, _) = offline_lib(&root);
        lib.set_online(false);
        crate::testlog::start();
        lib.progress("track/2", 61_000, tree::Progress::Paused)
            .unwrap();
        assert!(
            crate::testlog::lines()
                .iter()
                .any(|l| l.ends_with("outcome=skipped_offline_no_user")),
            "{:?}",
            crate::testlog::lines()
        );
        assert!(Store::in_dir(&root).read().is_empty());
    }

    #[test]
    fn going_online_asks_the_worker_to_send_what_waits() {
        let root = test_root("flush-trigger");
        let (lib, _) = offline_lib(&root);
        lib.shared.pending.set_user(Some("u1"));
        lib.set_online(false);
        lib.progress("track/2", 61_000, tree::Progress::Paused)
            .unwrap();
        let before = FLUSH_ASKED.with(std::cell::Cell::get);
        lib.set_online(false);
        assert_eq!(FLUSH_ASKED.with(std::cell::Cell::get), before, "no change");
        lib.set_online(true);
        assert_eq!(FLUSH_ASKED.with(std::cell::Cell::get), before + 1);
        lib.set_online(true);
        assert_eq!(FLUSH_ASKED.with(std::cell::Cell::get), before + 1, "once");
    }

    #[test]
    fn going_online_with_nothing_waiting_asks_for_nothing() {
        let root = test_root("flush-empty");
        let (lib, _) = offline_lib(&root);
        lib.set_online(false);
        let before = FLUSH_ASKED.with(std::cell::Cell::get);
        lib.set_online(true);
        assert_eq!(FLUSH_ASKED.with(std::cell::Cell::get), before);
    }

    #[test]
    fn the_play_order_and_snapshots_survive_a_restart() {
        let root = test_root("restart");
        let (lib, dir) = offline_lib(&root);
        let album = NodeId::parse("album/7").unwrap();
        lib.note_listing("album/7", album, &[track(1), track(2)]);
        keep(&lib, "track/1");
        drop(lib);
        let lib2 = Library::connect_with(&dead_server(), &root.join("token2"), quick()).unwrap();
        lib2.enable_cache(&dir, 1 << 20).unwrap();
        assert_eq!(lib2.play_queue("track/1"), ["track/2"]);
        assert!(lib2.local_path("track/1").is_some());
    }

    #[test]
    fn only_albums_and_mixes_pin_and_a_pin_survives_for_the_tracks_it_names() {
        let root = test_root("pin");
        let (lib, dir) = offline_lib(&root);
        assert!(lib.pin("music/albums").is_err());
        let album = NodeId::parse("album/7").unwrap();
        lib.note_listing("album/7", album, &[track(1), track(2)]);
        lib.set_online(false);
        assert_eq!(lib.pin("album/7").unwrap(), 2);
        let c = &lib.offline.get().unwrap().cache;
        assert_eq!(c.pinned_tracks("album/7").unwrap(), ["track/1", "track/2"]);
        lib.unpin("album/7");
        assert!(!c.is_pinned("album/7"));
        drop(lib);
        let _ = dir;
    }

    #[test]
    fn a_bad_media_id_and_a_bad_server_are_refused_before_any_call() {
        let path = std::env::temp_dir().join("pharos-auto-lib-bad");
        let e = Library::connect("http://pharos.example", &path)
            .err()
            .expect("cleartext");
        assert!(matches!(e, ContentError::Url(_)), "{e}");
        let lib = Library::connect_with(&dead_server(), &path, quick()).unwrap();
        let e = lib.children("track/x").expect_err("bad id");
        assert!(
            matches!(&e, ContentError::BadId(s) if s == "track/x"),
            "{e}"
        );
    }

    /// A worker whose token lives under `dir` (a test's `test_root`, bound
    /// before the worker so it outlives it).
    fn worker(dir: &Path) -> (Worker, Arc<Shared>, PathBuf) {
        let shared = Arc::new(Shared {
            inner: Mutex::new(Inner {
                auth: AuthState::SignedOut,
                last_error: String::new(),
                hook: None,
            }),
            changed: Condvar::new(),
            progress_queued: AtomicBool::new(false),
            pending: Store::in_dir(dir),
        });
        let token_path = dir.join("device.token");
        let w = Worker {
            base: dead_server(),
            token_path: token_path.clone(),
            shared: shared.clone(),
            link: None,
            owner_token: None,
            sync: None,
            qc: None,
            qc_gen: 0,
            qc_approved: Arc::default(),
            sign_out_retry: None,
            limit: Duration::from_secs(5),
        };
        (w, shared, token_path)
    }

    fn local_rt() -> (tokio::runtime::Runtime, tokio::task::LocalSet) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        (rt, tokio::task::LocalSet::new())
    }

    #[test]
    fn a_sign_out_disowns_the_pending_quickconnect_poller() {
        let root = test_root("signout-qc");
        let (mut w, shared, _) = worker(&root);
        let (events, _rx) = unbounded_channel::<(u64, Event)>();
        let (rt, local) = local_rt();
        local.block_on(&rt, async {
            w.start_sign_in(&events);
            let polling_as = w.qc_gen;
            assert!(w.qc.is_some());
            w.execute(&Op::SignOut, &events).await.unwrap();
            assert!(w.qc.is_none(), "poller aborted");
            assert_ne!(w.qc_gen, polling_as, "its queued events no longer match");
            w.on_event_if_current(polling_as, Event::Code("stale".into()))
                .await;
        });
        assert_eq!(shared.lock().auth, AuthState::SignedOut);
    }

    /// CR outside-diff (library.rs:1458): a stored session that resumes
    /// stops the QuickConnect poller and disowns its queued events.
    #[test]
    fn a_resumed_stored_session_disowns_the_quickconnect_poller() {
        struct Boot;
        impl pharos_api::server::bootstrap::Handler for Boot {}
        let approval = |token: &str| Event::Approved {
            bootstrap: pharos_api::server::bootstrap::client(Boot, &pharos_api::Connection::new()),
            closed: std::rc::Rc::new(std::cell::Cell::new(false)),
            session: pharos_api::server::session::client(
                HookSession(|| {}),
                &pharos_api::Connection::new(),
            ),
            token: token.to_owned(),
        };
        let root = test_root("resume-disowns-qc");
        let (mut w, shared, _) = worker(&root);
        let (events, _rx) = unbounded_channel::<(u64, Event)>();
        let (rt, local) = local_rt();
        local.block_on(&rt, async {
            // A link as the stored session's resume yields it.
            w.on_event(approval("tokA")).await;
            let link = w.link.take().expect("the approval opened no link");
            shared.lock().auth = AuthState::SignedOut;
            // QuickConnect is offering a sign-in, and its approval is queued.
            w.start_sign_in(&events);
            let polling_as = w.qc_gen;
            assert!(w.qc.is_some());
            RESUME_LINK.with(|r| *r.borrow_mut() = Some(link));
            let resumed = w.resume_link(&events, "tokA".to_owned()).await;
            assert!(matches!(resumed, Ok(Some(_))), "the resume did not link");
            assert!(w.qc.is_none(), "the poller kept running");
            assert_ne!(w.qc_gen, polling_as, "its queued events still match");
            // The approval queued before the resume is rejected: the resumed
            // link stays.
            w.on_event_if_current(polling_as, approval("tokB")).await;
            assert_eq!(
                w.link.as_ref().map(|l| l.token.as_str()),
                Some("tokA"),
                "a stale approval replaced the resumed session"
            );
        });
        assert_eq!(shared.lock().auth, AuthState::SignedIn);
    }

    /// A sign-out whose removal the folder could not make durable still
    /// signs out in memory, says it is not durable, and marks the token
    /// revoked (both the user's sign-out and the server's refusal).
    #[test]
    fn a_sign_out_that_is_not_durable_is_reported_and_still_signs_out() {
        use std::io::ErrorKind::Other;
        let root = test_root("signout-not-durable");
        let (mut w, shared, token_path) = worker(&root);
        let (events, _rx) = unbounded_channel::<(u64, Event)>();
        let (rt, local) = local_rt();
        for at in ["sign_out", "revoked"] {
            // Each case starts signed in, so the sign-out is what moves it.
            shared.set_auth(AuthState::SignedIn);
            assert_eq!(shared.lock().auth, AuthState::SignedIn, "{at}");
            token::store(&token_path, "tok").unwrap();
            crate::testlog::start();
            crate::token::tests::DIR_SYNC_ERRORS.with(|q| *q.borrow_mut() = vec![Other, Other]);
            local.block_on(&rt, async {
                if at == "sign_out" {
                    w.execute(&Op::SignOut, &events).await.unwrap();
                } else {
                    let _ = w.revoked(&events, Some("tok".to_owned()));
                }
            });
            crate::token::tests::DIR_SYNC_ERRORS.with(|q| q.borrow_mut().clear());
            assert_eq!(shared.lock().auth, AuthState::SignedOut, "{at}");
            assert!(token::load(&token_path).unwrap().is_none(), "{at}");
            let lines = crate::testlog::lines();
            // Not durable is said, and the token is marked as well, so a
            // crash that brings it back resumes nothing.
            assert!(
                lines
                    .iter()
                    .any(|l| l.contains("verdict=signed_out_not_durable")),
                "{at}: {lines:?}"
            );
            assert!(
                lines.iter().any(|l| l.contains(&format!(
                    "pharos: token forget verdict=marked_revoked at={at} reason=token_not_removed error=removal not durable"
                ))),
                "{at}: {lines:?}"
            );
        }
    }

    /// A sign-out whose token is readable but cannot be removed leaves the
    /// service signed out: the token is marked revoked, and the reload the
    /// credentials change asks for finds no token.
    // Fault injection exists in debug builds only.
    #[cfg(debug_assertions)]
    #[test]
    fn a_sign_out_whose_token_will_not_go_leaves_the_service_signed_out() {
        let root = test_root("signout-kept");
        let (mut w, shared, token_path) = worker(&root);
        let (events, _rx) = unbounded_channel::<(u64, Event)>();
        let (rt, local) = local_rt();
        token::store(&token_path, "tok").unwrap();
        crate::testlog::start();
        token::faults::REMOVE.with(|f| f.set(true));
        local.block_on(&rt, async {
            w.execute(&Op::SignOut, &events).await.unwrap();
        });
        token::faults::REMOVE.with(|f| f.set(false));
        assert!(
            std::fs::metadata(&token_path).is_ok(),
            "the fault removed it"
        );
        local.block_on(&rt, async {
            w.execute(&Op::Reload, &events).await.unwrap();
        });
        assert_eq!(shared.lock().auth, AuthState::SignedOut);
        let lines = crate::testlog::lines();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("verdict=marked_revoked at=sign_out")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(
                |l| l.contains("credentials reloaded: verdict=signed_out reason=no_token_file")
            ),
            "{lines:?}"
        );
    }

    /// A sign-out that could neither remove nor mark its token, retried
    /// once the file is gone but the folder still will not sync, marks the
    /// token the first one left: the worker kept its target, which the
    /// retry cannot read from a file that is not there.
    // Fault injection exists in debug builds only.
    #[cfg(debug_assertions)]
    #[test]
    fn a_sign_out_retry_marks_the_token_the_first_one_left() {
        use std::io::ErrorKind::Other;
        let root = test_root("signout-retry-target");
        let (mut w, shared, token_path) = worker(&root);
        let (events, _rx) = unbounded_channel::<(u64, Event)>();
        let (rt, local) = local_rt();
        token::store(&token_path, "tok").unwrap();
        shared.set_auth(AuthState::SignedIn);
        let fp = token::fingerprint("tok");
        // First: removed, the folder will not sync, the marker fails.
        crate::token::tests::DIR_SYNC_ERRORS.with(|q| *q.borrow_mut() = vec![Other, Other]);
        token::faults::MARKER.with(|f| f.set(true));
        let first = local.block_on(&rt, async { w.execute(&Op::SignOut, &events).await });
        token::faults::MARKER.with(|f| f.set(false));
        crate::token::tests::DIR_SYNC_ERRORS.with(|q| q.borrow_mut().clear());
        assert!(first.is_err(), "an unsafe sign-out reported success");
        assert_eq!(w.sign_out_retry.as_deref(), Some(fp.as_str()));
        // Retried: the file is gone, the folder still will not sync.
        crate::testlog::start();
        crate::token::tests::DIR_SYNC_ERRORS.with(|q| *q.borrow_mut() = vec![Other, Other]);
        let retry = local.block_on(&rt, async { w.execute(&Op::SignOut, &events).await });
        crate::token::tests::DIR_SYNC_ERRORS.with(|q| q.borrow_mut().clear());
        assert!(retry.is_ok(), "the retry failed");
        assert_ne!(
            token::marker(&token_path, &fp),
            token::Marker::Absent,
            "the retry left the token unmarked"
        );
        assert_eq!(w.sign_out_retry, None, "a safe end kept its retry target");
        assert!(
            crate::testlog::lines()
                .iter()
                .any(|l| l.contains("verdict=marked_revoked at=sign_out")),
            "{:?}",
            crate::testlog::lines()
        );
    }

    /// A sign-out whose token can be neither removed nor marked keeps the
    /// service signed out all the same: the reload the credentials change
    /// asks for refuses that token. A different token lifts the fence.
    // Fault injection exists in debug builds only.
    #[cfg(debug_assertions)]
    #[test]
    fn a_sign_out_whose_token_neither_goes_nor_is_marked_leaves_the_service_signed_out() {
        let root = test_root("signout-unsafe");
        let (mut w, shared, token_path) = worker(&root);
        let (events, _rx) = unbounded_channel::<(u64, Event)>();
        let (rt, local) = local_rt();
        token::store(&token_path, "tok").unwrap();
        shared.set_auth(AuthState::SignedIn);
        crate::testlog::start();
        token::faults::REMOVE.with(|f| f.set(true));
        token::faults::MARKER.with(|f| f.set(true));
        local.block_on(&rt, async {
            let _ = w.execute(&Op::SignOut, &events).await;
        });
        token::faults::REMOVE.with(|f| f.set(false));
        token::faults::MARKER.with(|f| f.set(false));
        assert_eq!(
            token::fence(&token_path),
            token::Fence::for_token(Some("tok")),
            "the sign-out did not fence the token it left"
        );
        local.block_on(&rt, async {
            w.execute(&Op::Reload, &events).await.unwrap();
        });
        assert_eq!(shared.lock().auth, AuthState::SignedOut);
        let lines = crate::testlog::lines();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("token read verdict=refused reason=sign_out_fence")),
            "the reload read the signed-out token: {lines:?}"
        );
        assert!(
            lines.iter().any(
                |l| l.contains("credentials reloaded: verdict=signed_out reason=no_token_file")
            ),
            "{lines:?}"
        );
        // A new sign-in's token is not the fenced one.
        token::store(&token_path, "tok2").unwrap();
        assert_eq!(w.load_token().unwrap().as_deref(), Some("tok2"));
        assert!(!token::fence(&token_path).refuses("tok2"));
    }

    /// The app's sign-out could neither remove nor mark the token: told to
    /// stay signed out, the service refuses that token on its next reload.
    #[test]
    fn a_service_told_to_stay_signed_out_refuses_that_token() {
        let root = test_root("stay-signed-out");
        let (mut w, shared, token_path) = worker(&root);
        let (events, _rx) = unbounded_channel::<(u64, Event)>();
        let (rt, local) = local_rt();
        token::store(&token_path, "tok").unwrap();
        shared.set_auth(AuthState::SignedIn);
        crate::testlog::start();
        // The app's sign-out fenced the token it could not end.
        token::add_fence(&token_path, &token::Fence::for_token(Some("tok")), "test");
        local.block_on(&rt, async {
            w.execute(&Op::StaySignedOut, &events).await.unwrap();
            w.execute(&Op::Reload, &events).await.unwrap();
        });
        assert_eq!(shared.lock().auth, AuthState::SignedOut);
        let lines = crate::testlog::lines();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("credentials stay signed out: verdict=fenced")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(
                |l| l.contains("credentials reloaded: verdict=signed_out reason=no_token_file")
            ),
            "the reload resumed the fenced token: {lines:?}"
        );
    }

    /// CR 4642574319: a stay-signed-out notice that reaches the worker
    /// after a newer sign-in stored its token keeps that session: only the
    /// fenced token is refused. The control is the test above.
    #[test]
    fn a_late_stay_signed_out_keeps_a_newer_sign_in() {
        let root = test_root("stay-signed-out-late");
        let (mut w, shared, token_path) = worker(&root);
        let (events, _rx) = unbounded_channel::<(u64, Event)>();
        let (rt, local) = local_rt();
        token::store(&token_path, "tok").unwrap();
        token::add_fence(&token_path, &token::Fence::for_token(Some("tok")), "test");
        // A newer sign-in, before the notice is handled.
        token::store(&token_path, "tok2").unwrap();
        shared.set_auth(AuthState::SignedIn);
        crate::testlog::start();
        local.block_on(&rt, async {
            w.execute(&Op::StaySignedOut, &events).await.unwrap();
        });
        assert_eq!(
            shared.lock().auth,
            AuthState::SignedIn,
            "the newer sign-in was dropped"
        );
        assert_eq!(w.load_token().unwrap().as_deref(), Some("tok2"));
        let lines = crate::testlog::lines();
        assert!(
            lines
                .iter()
                .any(|l| l
                    .contains("credentials stay signed out: verdict=kept reason=newer_sign_in")),
            "{lines:?}"
        );
    }

    /// A refusal ends the token its request was sent with: a replacement a
    /// sign-in stored since is kept, and the refused token, still on file,
    /// goes.
    #[test]
    fn a_revoked_session_ends_its_own_token_not_a_replacement() {
        let root = test_root("revoked-own");
        let (mut w, _shared, token_path) = worker(&root);
        let (events, _rx) = unbounded_channel::<(u64, Event)>();
        let (rt, local) = local_rt();
        token::store(&token_path, "tokB").unwrap();
        local.block_on(&rt, async {
            let _ = w.revoked(&events, Some("tokA".to_owned()));
        });
        assert_eq!(
            token::load(&token_path).unwrap().as_deref(),
            Some("tokB"),
            "the refusal of A's session removed B's token"
        );
        token::store(&token_path, "tokA").unwrap();
        local.block_on(&rt, async {
            let _ = w.revoked(&events, Some("tokA".to_owned()));
        });
        assert_eq!(token::load(&token_path).unwrap(), None);
    }

    /// A refusal that names no token leaves the token file alone: whatever
    /// is on file may be a replacement.
    #[test]
    fn a_refusal_naming_no_token_removes_nothing() {
        let root = test_root("revoked-none");
        let (mut w, _shared, token_path) = worker(&root);
        let (events, _rx) = unbounded_channel::<(u64, Event)>();
        let (rt, local) = local_rt();
        token::store(&token_path, "tokB").unwrap();
        local.block_on(&rt, async {
            let _ = w.revoked(&events, None);
        });
        assert_eq!(
            token::load(&token_path).unwrap().as_deref(),
            Some("tokB"),
            "a refusal naming no token ended the token on file"
        );
    }

    /// A session QuickConnect approved ends its own token when the server
    /// refuses it: a replacement token stored since is left as it is. Run
    /// through the real approval path over an in-process session whose
    /// media token is refused on the refresh.
    #[test]
    fn a_quickconnect_session_refused_leaves_a_replacement_token() {
        struct Session(std::cell::Cell<u32>);
        impl pharos_api::server::session::Handler for Session {
            fn media_token(
                self: std::rc::Rc<Self>,
                _: session::MediaTokenParams,
                results: &mut session::MediaTokenResults,
            ) -> impl std::future::Future<Output = Result<(), capnp::Error>> {
                let n = self.0.get();
                self.0.set(n + 1);
                let r = results.get().init_result();
                if n == 0 {
                    // Expired at once: the next call refreshes it.
                    let mut t = r.init_token();
                    t.set_token("media");
                    t.set_expires_at_ms(0);
                } else {
                    pharos_api::Denial::Revoked { reason: "revoked" }.write(r.init_error());
                }
                std::future::ready(Ok(()))
            }
        }
        struct Boot;
        impl pharos_api::server::bootstrap::Handler for Boot {}
        let root = test_root("qc-revoked-own");
        let (mut w, _shared, token_path) = worker(&root);
        let (events, _rx) = unbounded_channel::<(u64, Event)>();
        let (rt, local) = local_rt();
        local.block_on(&rt, async {
            w.on_event(Event::Approved {
                bootstrap: pharos_api::server::bootstrap::client(
                    Boot,
                    &pharos_api::Connection::new(),
                ),
                closed: std::rc::Rc::new(std::cell::Cell::new(false)),
                session: pharos_api::server::session::client(
                    Session(std::cell::Cell::new(0)),
                    &pharos_api::Connection::new(),
                ),
                token: "tokA".to_owned(),
            })
            .await;
        });
        assert!(w.link.is_some(), "the approval opened no link");
        assert_eq!(token::load(&token_path).unwrap().as_deref(), Some("tokA"));
        // Another sign-in stores B while A's link is still open.
        token::store(&token_path, "tokB").unwrap();
        let out = local.block_on(&rt, w.execute(&Op::Children(NodeId::Root), &events));
        assert!(matches!(out, Err(ContentError::NeedsSignIn)), "not refused");
        assert_eq!(
            token::load(&token_path).unwrap().as_deref(),
            Some("tokB"),
            "the refusal of A's QuickConnect session removed B's token"
        );
    }

    /// CR 4638660894: a read that finds B on file while A is fenced
    /// returns B and leaves A's fence standing. Only a store replaces a
    /// fence; a read from before a sign-out's fence never clears it.
    #[test]
    fn a_read_of_another_token_does_not_lift_the_fence() {
        let root = test_root("fence-not-lifted");
        let (mut w, _shared, token_path) = worker(&root);
        token::store(&token_path, "tokB").unwrap();
        token::add_fence(&token_path, &token::Fence::for_token(Some("tokA")), "test");
        assert_eq!(w.load_token().unwrap().as_deref(), Some("tokB"));
        assert_eq!(
            token::fence(&token_path),
            token::Fence::for_token(Some("tokA")),
            "a read lifted the fence"
        );
        token::add_fence(&token_path, &token::Fence::for_token(Some("tokB")), "test");
        assert_eq!(
            w.load_token().unwrap(),
            None,
            "B was read through its fence"
        );
    }

    /// CR 4637783594: a link opened with a token fenced since is not
    /// reused: the next call drops it and asks for a sign-in, sending
    /// nothing with the fenced token.
    #[test]
    fn a_fenced_token_is_not_used_through_an_open_link() {
        struct Session;
        impl pharos_api::server::session::Handler for Session {
            fn media_token(
                self: std::rc::Rc<Self>,
                _: session::MediaTokenParams,
                results: &mut session::MediaTokenResults,
            ) -> impl std::future::Future<Output = Result<(), capnp::Error>> {
                let mut t = results.get().init_result().init_token();
                t.set_token("media");
                t.set_expires_at_ms(u64::MAX);
                std::future::ready(Ok(()))
            }
        }
        struct Boot;
        impl pharos_api::server::bootstrap::Handler for Boot {}
        let root = test_root("fence-open-link");
        let (mut w, _shared, token_path) = worker(&root);
        let (events, _rx) = unbounded_channel::<(u64, Event)>();
        let (rt, local) = local_rt();
        local.block_on(&rt, async {
            w.on_event(Event::Approved {
                bootstrap: pharos_api::server::bootstrap::client(
                    Boot,
                    &pharos_api::Connection::new(),
                ),
                closed: std::rc::Rc::new(std::cell::Cell::new(false)),
                session: pharos_api::server::session::client(
                    Session,
                    &pharos_api::Connection::new(),
                ),
                token: "tokA".to_owned(),
            })
            .await;
        });
        assert!(w.link.is_some(), "the approval opened no link");
        token::add_fence(&token_path, &token::Fence::for_token(Some("tokA")), "test");
        let out = local.block_on(&rt, w.execute(&Op::Children(NodeId::Root), &events));
        assert!(
            matches!(&out, Err(ContentError::NeedsSignIn)),
            "{:?}",
            out.err()
        );
        assert!(w.link.is_none(), "the fenced link was kept");
    }

    /// CR 4638660884: a sign-out that fences the token while a media
    /// token refresh is out is honored when the refresh returns: the link
    /// is dropped and nothing is sent with the fenced token.
    #[test]
    fn a_fence_set_during_a_refresh_is_honored_after_it() {
        thread_local! {
            /// The token file to fence from inside the refresh, once armed.
            static FENCE_AT: std::cell::RefCell<Option<PathBuf>> =
                const { std::cell::RefCell::new(None) };
        }
        struct Session;
        impl pharos_api::server::session::Handler for Session {
            fn media_token(
                self: std::rc::Rc<Self>,
                _: session::MediaTokenParams,
                results: &mut session::MediaTokenResults,
            ) -> impl std::future::Future<Output = Result<(), capnp::Error>> {
                if let Some(path) = FENCE_AT.with(|f| f.borrow_mut().take()) {
                    token::add_fence(&path, &token::Fence::for_token(Some("tokA")), "test");
                }
                let mut t = results.get().init_result().init_token();
                t.set_token("media");
                // Always due: every call refreshes.
                t.set_expires_at_ms(0);
                std::future::ready(Ok(()))
            }
        }
        struct Boot;
        impl pharos_api::server::bootstrap::Handler for Boot {}
        let root = test_root("fence-during-refresh");
        let (mut w, _shared, token_path) = worker(&root);
        let (events, _rx) = unbounded_channel::<(u64, Event)>();
        let (rt, local) = local_rt();
        local.block_on(&rt, async {
            w.on_event(Event::Approved {
                bootstrap: pharos_api::server::bootstrap::client(
                    Boot,
                    &pharos_api::Connection::new(),
                ),
                closed: std::rc::Rc::new(std::cell::Cell::new(false)),
                session: pharos_api::server::session::client(
                    Session,
                    &pharos_api::Connection::new(),
                ),
                token: "tokA".to_owned(),
            })
            .await;
        });
        assert!(w.link.is_some(), "the approval opened no link");
        FENCE_AT.with(|f| *f.borrow_mut() = Some(token_path.clone()));
        crate::testlog::start();
        let out = local.block_on(&rt, w.execute(&Op::Children(NodeId::Root), &events));
        assert!(
            matches!(&out, Err(ContentError::NeedsSignIn)),
            "{:?}",
            out.err()
        );
        assert!(w.link.is_none(), "the fenced link was kept");
        // CR 4642574342: as at the entry check, the token file is looked
        // up: the fenced token reads as none, so QuickConnect starts.
        assert!(w.qc.is_some(), "no sign-in started after the fence");
        let lines = crate::testlog::lines();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("token read verdict=refused reason=service_fence at=refresh")),
            "{lines:?}"
        );
    }

    /// CR reply 4644229275: the service holds a link on A, fenced, when the
    /// phone has stored B. StaySignedOut drops A's link and resumes with B,
    /// as a reload would: SignedOut is not reported and QuickConnect is not
    /// stopped over a usable token.
    #[test]
    fn a_stay_signed_out_over_a_fenced_link_resumes_the_stored_token() {
        struct Boot;
        impl pharos_api::server::bootstrap::Handler for Boot {}
        let root = test_root("stay-signed-out-resumes");
        let (mut w, shared, token_path) = worker(&root);
        let (events, _rx) = unbounded_channel::<(u64, Event)>();
        let (rt, local) = local_rt();
        local.block_on(&rt, async {
            w.on_event(Event::Approved {
                bootstrap: pharos_api::server::bootstrap::client(
                    Boot,
                    &pharos_api::Connection::new(),
                ),
                closed: std::rc::Rc::new(std::cell::Cell::new(false)),
                session: pharos_api::server::session::client(
                    HookSession(|| {}),
                    &pharos_api::Connection::new(),
                ),
                token: "tokA".to_owned(),
            })
            .await;
        });
        assert!(w.link.is_some(), "the approval opened no link");
        token::add_fence(&token_path, &token::Fence::for_token(Some("tokA")), "test");
        token::store(&token_path, "tokB").unwrap();
        RESUMED_WITH.with(|r| r.borrow_mut().clear());
        crate::testlog::start();
        let _ = local.block_on(&rt, w.execute(&Op::StaySignedOut, &events));
        let lines = crate::testlog::lines();
        assert_eq!(
            RESUMED_WITH.with(|r| r.borrow().clone()),
            ["tokB".to_owned()],
            "B was not used"
        );
        assert_ne!(
            shared.lock().auth,
            AuthState::SignedOut,
            "SignedOut was reported"
        );
        assert!(
            lines.iter().any(|l| l.contains(
                "credentials stay signed out: verdict=resumed_stored reason=fenced_link_dropped"
            )),
            "{lines:?}"
        );
        assert!(
            !lines
                .iter()
                .any(|l| l.contains("verdict=fenced reason=token_neither")),
            "{lines:?}"
        );
    }

    /// CR 4646280193: StaySignedOut drops a fenced link, and the lookup
    /// for a token to resume fails. The service is signed out (no link is
    /// left), says so, and returns the error.
    #[test]
    fn a_stay_signed_out_whose_token_lookup_fails_signs_out() {
        struct Boot;
        impl pharos_api::server::bootstrap::Handler for Boot {}
        let root = test_root("stay-signed-out-lookup-fails");
        let (mut w, shared, token_path) = worker(&root);
        let (events, _rx) = unbounded_channel::<(u64, Event)>();
        let (rt, local) = local_rt();
        local.block_on(&rt, async {
            w.on_event(Event::Approved {
                bootstrap: pharos_api::server::bootstrap::client(
                    Boot,
                    &pharos_api::Connection::new(),
                ),
                closed: std::rc::Rc::new(std::cell::Cell::new(false)),
                session: pharos_api::server::session::client(
                    HookSession(|| {}),
                    &pharos_api::Connection::new(),
                ),
                token: "tokA".to_owned(),
            })
            .await;
        });
        assert!(w.link.is_some(), "the approval opened no link");
        assert_ne!(shared.lock().auth, AuthState::SignedOut);
        token::add_fence(&token_path, &token::Fence::for_token(Some("tokA")), "test");
        // A token file that cannot be read.
        let _ = std::fs::remove_file(&token_path);
        std::fs::create_dir_all(&token_path).unwrap();
        crate::testlog::start();
        let result = local.block_on(&rt, w.execute(&Op::StaySignedOut, &events));
        let lines = crate::testlog::lines();
        assert!(result.is_err(), "the lookup error was not returned");
        assert!(w.link.is_none());
        assert_eq!(shared.lock().auth, AuthState::SignedOut, "{lines:?}");
        // CR review 6018104500 (library.rs:1147): the log never carries the
        // token file's path.
        let shown = token_path.display().to_string();
        assert!(
            lines.iter().all(|l| !l.contains(&shown)),
            "the token path was logged: {lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.contains(
                "credentials stay signed out: verdict=signed_out reason=token_lookup_failed"
            )),
            "{lines:?}"
        );
    }

    /// CR review 6018104500 (library.rs:1125): with no link open, a token
    /// file that cannot be read is a failed lookup, not an absent token:
    /// QuickConnect stops, the service is signed out and the error comes
    /// back.
    #[test]
    fn a_stay_signed_out_with_no_link_and_an_unreadable_token_fails() {
        let root = test_root("stay-signed-out-no-link-unreadable");
        let (mut w, shared, token_path) = worker(&root);
        let (events, _rx) = unbounded_channel::<(u64, Event)>();
        let (rt, local) = local_rt();
        assert!(w.link.is_none());
        std::fs::create_dir_all(&token_path).unwrap();
        crate::testlog::start();
        let result = local.block_on(&rt, w.execute(&Op::StaySignedOut, &events));
        let lines = crate::testlog::lines();
        assert!(result.is_err(), "the lookup error was swallowed: {lines:?}");
        assert_eq!(shared.lock().auth, AuthState::SignedOut, "{lines:?}");
        assert!(
            lines
                .iter()
                .any(|l| l.contains("reason=token_lookup_failed linked=false")),
            "{lines:?}"
        );
    }

    /// A session whose media token call runs `on_call` first.
    struct HookSession(fn());
    impl pharos_api::server::session::Handler for HookSession {
        fn media_token(
            self: std::rc::Rc<Self>,
            _: session::MediaTokenParams,
            results: &mut session::MediaTokenResults,
        ) -> impl std::future::Future<Output = Result<(), capnp::Error>> {
            (self.0)();
            let mut t = results.get().init_result().init_token();
            t.set_token("media");
            t.set_expires_at_ms(u64::MAX);
            std::future::ready(Ok(()))
        }
        fn me(
            self: std::rc::Rc<Self>,
            _: session::MeParams,
            results: &mut session::MeResults,
        ) -> impl std::future::Future<Output = Result<(), capnp::Error>> {
            let me = HOOK_ME.with(std::cell::Cell::get);
            if me == MeAnswer::User {
                results
                    .get()
                    .init_result()
                    .init_me()
                    .init_id()
                    .set_uuid(&[0xbb; 16]);
            }
            async move {
                match me {
                    MeAnswer::Unimplemented => Err(capnp::Error::unimplemented("me".into())),
                    MeAnswer::Hangs => std::future::pending().await,
                    MeAnswer::User => Ok(()),
                }
            }
        }
    }

    /// What a hook session's `me` does.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum MeAnswer {
        Unimplemented,
        Hangs,
        User,
    }

    /// The user id a hook session's `me` names (`MeAnswer::User`).
    const HOOK_USER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    thread_local! {
        static HOOK_ME: std::cell::Cell<MeAnswer> =
            const { std::cell::Cell::new(MeAnswer::Unimplemented) };
    }

    fn queued_for(user: &str, item: &str) -> PendingPlay {
        PendingPlay {
            user: user.into(),
            item: item.into(),
            position_ms: 61_000,
            finished: false,
            at_ms: 1_700_000_000_000,
        }
    }

    /// CR 5054106578: a sign-in on another account's token makes the offline
    /// queue's owner unknown at once, and the new account's user is learned
    /// on its link, so a play offline after it is never filed under the
    /// previous account. Records already queued keep the user they name.
    #[test]
    fn a_new_accounts_sign_in_replaces_the_offline_owner() {
        let root = test_root("qc-owner");
        let (mut w, shared, _) = worker(&root);
        let (rt, local) = local_rt();
        shared.pending.set_user(Some("aaaa"));
        w.owner_token = Some("tokA".into());
        shared.pending.queue(queued_for("aaaa", "2"));
        HOOK_ME.with(|m| m.set(MeAnswer::User));
        approve(&mut w, &rt, &local, || {}, "tokB");
        assert_ne!(shared.pending.user().as_deref(), Some("aaaa"));
        assert_eq!(w.owner_token.as_deref(), Some("tokB"));
        local.block_on(&rt, async {
            for _ in 0..100 {
                if w.sync.as_ref().is_some_and(|s| s.handle.is_finished()) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        });
        HOOK_ME.with(|m| m.set(MeAnswer::Unimplemented));
        assert_eq!(shared.pending.user().as_deref(), Some(HOOK_USER));
        assert!(w.sync.as_ref().is_some_and(|s| s.state.done.get()));
        assert_eq!(
            shared.pending.read().for_user("aaaa"),
            vec![queued_for("aaaa", "2")],
            "the previous account's record stays its own"
        );
        // A reconnect on the same token keeps the owner.
        w.owner_for("tokB", "resume");
        assert_eq!(shared.pending.user().as_deref(), Some(HOOK_USER));
        // A sign-out forgets it.
        w.forget_owner("sign_out");
        assert_eq!(shared.pending.user(), None);
        assert!(w.sync.is_none());
    }

    /// CR 5054106582: the replay runs beside the command that found the new
    /// connection: a server slow to answer it leaves the command its whole
    /// time limit, and a send asked for meanwhile runs when it ends.
    #[test]
    fn the_offline_replay_never_holds_a_command() {
        let root = test_root("replay-beside");
        let (mut w, shared, _) = worker(&root);
        let (rt, local) = local_rt();
        let (events, _rx) = unbounded_channel::<(u64, Event)>();
        shared.pending.set_user(Some(HOOK_USER));
        shared.pending.queue(queued_for(HOOK_USER, "2"));
        HOOK_ME.with(|m| m.set(MeAnswer::Hangs));
        approve(&mut w, &rt, &local, || {}, "tokB");
        let done = local.block_on(&rt, async {
            tokio::time::timeout(
                Duration::from_secs(2),
                w.execute(&Op::FlushProgress, &events),
            )
            .await
        });
        HOOK_ME.with(|m| m.set(MeAnswer::Unimplemented));
        assert!(
            matches!(done, Ok(Ok(Out::Done))),
            "the command waited for the replay"
        );
        let sync = w.sync.as_ref().expect("a sync runs");
        assert!(!sync.handle.is_finished(), "still waiting on the server");
        assert!(sync.state.again.get(), "the asked-for send is remembered");
        assert!(!sync.state.done.get());
        assert_eq!(shared.pending.read().for_user(HOOK_USER).len(), 1);
    }

    struct HookBoot;
    impl pharos_api::server::bootstrap::Handler for HookBoot {}

    thread_local! {
        /// The token file a hook session fences, once armed.
        static HOOK_PATH: std::cell::RefCell<Option<PathBuf>> =
            const { std::cell::RefCell::new(None) };
    }

    fn approve(
        w: &mut Worker,
        rt: &tokio::runtime::Runtime,
        local: &tokio::task::LocalSet,
        on_call: fn(),
        token: &str,
    ) {
        local.block_on(rt, async {
            w.on_event(Event::Approved {
                bootstrap: pharos_api::server::bootstrap::client(
                    HookBoot,
                    &pharos_api::Connection::new(),
                ),
                closed: std::rc::Rc::new(std::cell::Cell::new(false)),
                session: pharos_api::server::session::client(
                    HookSession(on_call),
                    &pharos_api::Connection::new(),
                ),
                token: token.to_owned(),
            })
            .await;
        });
    }

    /// CR 4640611270: a sign-out that fences the approved token while the
    /// QuickConnect media token call is out is honored when it returns:
    /// no link is published and the worker does not sign in.
    #[test]
    fn a_fence_set_during_a_quickconnect_approval_is_honored() {
        let root = test_root("fence-during-qc");
        let (mut w, shared, token_path) = worker(&root);
        HOOK_PATH.with(|p| *p.borrow_mut() = Some(token_path.clone()));
        let (rt, local) = local_rt();
        crate::testlog::start();
        approve(
            &mut w,
            &rt,
            &local,
            || {
                if let Some(path) = HOOK_PATH.with(|p| p.borrow_mut().take()) {
                    token::add_fence(&path, &token::Fence::for_token(Some("tokA")), "test");
                }
            },
            "tokA",
        );
        let lines = crate::testlog::lines();
        assert!(w.link.is_none(), "a fenced approval opened a link");
        assert_ne!(shared.lock().auth, AuthState::SignedIn);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("reason=service_fence at=quickconnect")),
            "{lines:?}"
        );
    }

    /// CR 4640611326: an approval whose token store cannot be confirmed
    /// does not sign in.
    #[test]
    fn a_quickconnect_approval_whose_store_is_incomplete_stops() {
        let root = test_root("qc-store-incomplete");
        let (mut w, shared, _) = worker(&root);
        let (rt, local) = local_rt();
        token::tests::FAIL_READ_BACK.with(|f| f.set(true));
        approve(&mut w, &rt, &local, || {}, "tokA");
        token::tests::FAIL_READ_BACK.with(|f| f.set(false));
        assert!(w.link.is_none(), "an unconfirmed store signed in");
        assert_ne!(shared.lock().auth, AuthState::SignedIn);
    }

    /// CR review 6018104500 (library.rs:1073-1076): an approval whose token
    /// the store refuses (here, empty) does not sign in from memory, and
    /// the consumed code is cleared; an I/O failure still falls back.
    #[test]
    fn a_quickconnect_approval_the_store_refuses_does_not_sign_in() {
        let root = test_root("qc-store-refused");
        let (mut w, shared, _) = worker(&root);
        let (rt, local) = local_rt();
        shared.set_auth(AuthState::Pending {
            code: "123456".to_owned(),
        });
        approve(&mut w, &rt, &local, || {}, "");
        assert!(w.link.is_none(), "a refused credential signed in");
        assert_eq!(shared.lock().auth, AuthState::SignedOut);
    }

    /// CR 4644634491: an approval whose store is incomplete, reached while
    /// its code shows (Pending), leaves the service signed out, not Pending
    /// with the consumed code: the next browse waits for a new code.
    #[test]
    fn an_incomplete_store_clears_the_consumed_code() {
        let root = test_root("qc-store-incomplete-pending");
        let (mut w, shared, _) = worker(&root);
        let (rt, local) = local_rt();
        shared.set_auth(AuthState::Pending {
            code: "123456".to_owned(),
        });
        token::tests::FAIL_READ_BACK.with(|f| f.set(true));
        approve(&mut w, &rt, &local, || {}, "tokA");
        token::tests::FAIL_READ_BACK.with(|f| f.set(false));
        assert_eq!(
            shared.lock().auth,
            AuthState::SignedOut,
            "the consumed code is still shown"
        );
    }

    /// CR 4640611278: an open link whose token is fenced is dropped, and the
    /// stored token is looked up as for no link: a usable replacement is
    /// resumed (here the server is unreachable, so the resume is what
    /// fails), not a bare NeedsSignIn.
    #[test]
    fn a_fenced_link_falls_through_to_the_stored_token() {
        let root = test_root("fenced-link-falls-through");
        let (mut w, _shared, token_path) = worker(&root);
        let (events, _rx) = unbounded_channel::<(u64, Event)>();
        let (rt, local) = local_rt();
        approve(&mut w, &rt, &local, || {}, "tokA");
        assert!(w.link.is_some());
        token::store(&token_path, "tokB").unwrap();
        token::add_fence(&token_path, &token::Fence::for_token(Some("tokA")), "test");
        let out = local.block_on(&rt, w.link(&events));
        assert!(
            matches!(&out, Err(ContentError::Connect { .. })),
            "the replacement was not resumed: {:?}",
            out.err()
        );
        token::clear_fence(&token_path);
    }

    /// CR 4637783547: a sign-out fences the token `end_session` targeted
    /// under the file lock, not one read before it. A replaces nothing
    /// here: B is stored in between, cannot be removed or marked, and B is
    /// what the fence names.
    #[cfg(debug_assertions)]
    #[test]
    fn a_sign_out_fences_the_token_it_targeted() {
        let root = test_root("fence-targeted");
        let (mut w, _shared, token_path) = worker(&root);
        token::store(&token_path, "tokA").unwrap();
        let swap = token_path.clone();
        BEFORE_END_SESSION.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                token::store(&swap, "tokB").unwrap();
                token::faults::REMOVE.with(|f| f.set(true));
                token::faults::MARKER.with(|f| f.set(true));
            }));
        });
        let out = w.end_session("sign_out", None);
        token::faults::REMOVE.with(|f| f.set(false));
        token::faults::MARKER.with(|f| f.set(false));
        assert!(out.is_err(), "{out:?}");
        assert_eq!(
            token::fence(&token_path),
            token::Fence::for_token(Some("tokB"))
        );
    }

    /// A fence set before any library is connected (the app signed out and
    /// could neither remove nor mark its token) holds for a worker that
    /// connects afterwards; a different token is not fenced.
    #[test]
    fn a_fence_set_before_the_service_connects_holds_for_its_worker() {
        let root = test_root("fence-before-connect");
        let (mut w, shared, token_path) = worker(&root);
        let (events, _rx) = unbounded_channel::<(u64, Event)>();
        let (rt, local) = local_rt();
        token::store(&token_path, "tok").unwrap();
        token::add_fence(&token_path, &token::Fence::for_token(Some("tok")), "test");
        local.block_on(&rt, async {
            w.execute(&Op::Reload, &events).await.unwrap();
        });
        assert_eq!(shared.lock().auth, AuthState::SignedOut);
        assert_eq!(
            w.load_token().unwrap(),
            None,
            "the new worker read the fenced token"
        );
        token::store(&token_path, "tok2").unwrap();
        assert_eq!(w.load_token().unwrap().as_deref(), Some("tok2"));
    }

    #[test]
    fn a_reload_disowns_the_pending_quickconnect_poller() {
        let root = test_root("reload-qc");
        let (mut w, _, _) = worker(&root);
        let (events, _rx) = unbounded_channel::<(u64, Event)>();
        let (rt, local) = local_rt();
        local.block_on(&rt, async {
            w.start_sign_in(&events);
            let before = w.qc_gen;
            w.execute(&Op::Reload, &events).await.unwrap();
            assert_ne!(w.qc_gen, before);
        });
    }

    #[test]
    fn a_revoked_session_forgets_the_token_and_starts_quickconnect() {
        let root = test_root("revoked");
        let (mut w, shared, token_path) = worker(&root);
        token::store(&token_path, "stale-token").unwrap();
        let (events, _rx) = unbounded_channel::<(u64, Event)>();
        let (rt, local) = local_rt();
        local.block_on(&rt, async {
            let e = w.revoked(&events, Some("stale-token".to_owned()));
            assert!(matches!(e, ContentError::NeedsSignIn), "{e}");
            assert!(w.qc.is_some(), "QuickConnect started");
        });
        assert!(token::load(&token_path).unwrap().is_none());
        assert_eq!(shared.lock().auth, AuthState::SignedOut);
    }

    /// A chunked download of unknown length, held in the middle of its
    /// window, is on the library's outstanding figure (what a host that
    /// shares the disk reads), and gone when the job ends. The downloader
    /// is the real one over the real cache, resolving to a local server
    /// (the library's own resolver needs the server's node protocol).
    #[test]
    fn unpinning_wakes_the_downloader() {
        use crate::prefetch::{Downloader, Resolver, Tuning};
        let dir = TmpDir::new("lib-unpin-wake");
        let lib = Library::connect_with(&dead_server(), &dir.join("token"), quick()).unwrap();
        let cache = Arc::new(
            Cache::open_with_probe(&dir.join("cache"), 100 << 30, Box::new(|_| Ok(u64::MAX)))
                .unwrap(),
        );
        let resolve: Resolver =
            Arc::new(|_| Err(crate::prefetch::ResolveError::Permanent("none".into())));
        let downloader = Downloader::start(cache.clone(), resolve, Tuning::default()).unwrap();
        assert!(lib
            .offline
            .set(Offline {
                cache: cache.clone(),
                downloader,
            })
            .is_ok());
        let before = lib.offline.get().unwrap().downloader.wakes();
        lib.unpin("album/a");
        assert_eq!(
            lib.offline.get().unwrap().downloader.wakes(),
            before + 1,
            "Library::unpin left the downloader asleep"
        );
    }

    #[test]
    fn a_download_held_mid_window_is_outstanding_until_the_job_ends() {
        use crate::prefetch::{Downloader, Resolver, Tuning, FREE_CHECK_BYTES};
        use crate::testserver::{Script, TestServer};
        // Declared before the library and downloader, the folder drops
        // after them, even when an assertion fails.
        let dir = TmpDir::new("lib-window");
        let size = usize::try_from(FREE_CHECK_BYTES * 2).unwrap();
        let (script, release, reached) = Script::default()
            .file("/audio/1", vec![7u8; size])
            .chunked()
            .hold_after(64 * 1024);
        let srv = Arc::new(TestServer::start(script));
        let lib = Library::connect_with(&dead_server(), &dir.join("token"), quick()).unwrap();
        // A fixed, ample free space: the temp filesystem's own is not the
        // subject, and under the guard it would refuse every reservation.
        let cache = Arc::new(
            Cache::open_with_probe(&dir.join("cache"), 100 << 30, Box::new(|_| Ok(u64::MAX)))
                .unwrap(),
        );
        let s2 = srv.clone();
        let resolve: Resolver = Arc::new(move |_| Ok(s2.url_with_token("/audio/1", "t")));
        let downloader = Downloader::start(cache.clone(), resolve, Tuning::default()).unwrap();
        downloader.set_online(true);
        assert!(lib
            .offline
            .set(Offline {
                cache: cache.clone(),
                downloader,
            })
            .is_ok());
        assert_eq!(lib.music_outstanding_bytes(), 0);
        lib.prefetch(&["track/1".to_owned()]);
        // The server has stopped mid-body: the download is in its window.
        let mut waited = 0;
        while !reached.load(Ordering::SeqCst) {
            waited += 1;
            assert!(waited < 10_000, "the server never reached the hold");
            std::thread::sleep(Duration::from_millis(1));
        }
        // The server's hold is set once its bytes reach the socket, not the
        // disk: wait for the downloader to land them all in the `.part`.
        let hold = 64 * 1024;
        let part = cache.part_path("track/1");
        let landed = || std::fs::metadata(&part).map_or(0, |m| m.len());
        let mut waited = 0;
        while landed() < hold || lib.music_in_progress_bytes().unwrap_or(0) < hold {
            waited += 1;
            assert!(
                waited < 10_000,
                "the .part never reached the hold: {} on disk, {:?} in progress",
                landed(),
                lib.music_in_progress_bytes()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        // The window is claimed whole: what has landed of it in the `.part`,
        // and what is still owed of it (never the landed bytes again), from
        // one read, as a host reads them.
        let pending = lib.music_pending();
        let written = pending.written.unwrap_or(0);
        let outstanding = pending.owed;
        assert_eq!(
            written + outstanding,
            FREE_CHECK_BYTES,
            "the window is not claimed whole: {written} written, {outstanding} owed"
        );
        assert_eq!(
            outstanding,
            FREE_CHECK_BYTES - written,
            "the bytes already written are still counted as owed"
        );
        release.store(true, Ordering::SeqCst);
        let o = lib.offline.get().unwrap();
        assert!(o.downloader.wait_idle(Duration::from_secs(20)));
        assert_eq!(lib.music_outstanding_bytes(), 0, "kept after the job ended");
    }

    /// A library over the real cache and downloader, resolving `track/N` to
    /// `/audio/N` on a local server (the library's own resolver needs the
    /// server's node protocol), with a fixed, ample free space.
    struct HeldRig {
        lib: Library,
        _srv: Arc<crate::testserver::TestServer>,
        // Fields drop in declaration order: last, so the folder goes only
        // after the library's downloader has shut down.
        _cleanup: TmpDir,
    }

    fn held_rig(tag: &str, script: crate::testserver::Script) -> HeldRig {
        use crate::prefetch::{Downloader, Resolver, Tuning};
        let dir = TmpDir::new(&format!("lib-{tag}"));
        let srv = Arc::new(crate::testserver::TestServer::start(script));
        let lib = Library::connect_with(&dead_server(), &dir.join("token"), quick()).unwrap();
        let cache = Arc::new(
            Cache::open_with_probe(&dir.join("cache"), 100 << 30, Box::new(|_| Ok(u64::MAX)))
                .unwrap(),
        );
        let s2 = srv.clone();
        let resolve: Resolver = Arc::new(move |id| {
            let n = id.rsplit('/').next().unwrap_or("1");
            Ok(s2.url_with_token(&format!("/audio/{n}"), "t"))
        });
        let downloader = Downloader::start(cache.clone(), resolve, Tuning::default()).unwrap();
        downloader.set_online(true);
        assert!(lib.offline.set(Offline { cache, downloader }).is_ok());
        HeldRig {
            lib,
            _srv: srv,
            _cleanup: dir,
        }
    }

    fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
        let mut waited = 0;
        while !ok() {
            waited += 1;
            assert!(waited < 10_000, "never: {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// What a video admission against the shared cap reads from the music
    /// cache, as the phone's budget sums it: finished bytes, bytes still to
    /// come and bytes already written to a `.part`. A video of `video` bytes
    /// fits under `cap` only when that sum leaves it room.
    fn video_fits(lib: &Library, cap: u64, video: u64) -> bool {
        let used = lib.offline_summary().map_or(0, |s| s.used_bytes);
        let claimed = used
            .saturating_add(lib.music_outstanding_bytes())
            .saturating_add(lib.music_in_progress_bytes().unwrap_or(u64::MAX));
        claimed.saturating_add(video) <= cap
    }

    /// A known-length download paused after its reservation was refreshed to
    /// what is left: the bytes already written are in the cap figure, so a
    /// video that fits only without them is refused.
    #[test]
    fn a_video_is_refused_after_a_music_reservation_refresh() {
        use crate::prefetch::FREE_CHECK_BYTES;
        use crate::testserver::Script;
        let size = usize::try_from(FREE_CHECK_BYTES * 3).unwrap();
        let hold_at = usize::try_from(FREE_CHECK_BYTES + (1 << 20)).unwrap();
        let (script, release, reached) = Script::default()
            .file("/audio/1", vec![7u8; size])
            .hold_after(hold_at);
        let rig = held_rig("refresh", script);
        let lib = &rig.lib;
        lib.prefetch(&["track/1".to_owned()]);
        wait_until("the server holding", || reached.load(Ordering::SeqCst));
        // The refresh has moved the reservation's baseline past the bytes
        // written before it (the outstanding figure alone would also fall
        // as bytes land against the first reservation).
        let total = u64::try_from(size).unwrap();
        let cache = &lib.offline.get().unwrap().cache;
        wait_until("the reservation refreshed", || {
            cache
                .reservation("track/1")
                .is_some_and(|(_, at_len)| at_len >= FREE_CHECK_BYTES)
        });
        let r = lib.music_outstanding_bytes();
        assert!(r > 0 && r <= total - FREE_CHECK_BYTES, "outstanding {r}");
        let written = lib.music_in_progress_bytes().unwrap();
        assert!(
            written >= FREE_CHECK_BYTES,
            "written bytes not counted: {written}"
        );
        // A video that fits beside the remainder alone, not beside the
        // written bytes too.
        let video = 1 << 20;
        let cap = lib.music_outstanding_bytes() + video + 1;
        assert!(
            lib.music_outstanding_bytes() + video <= cap,
            "the scenario does not fit without the written bytes"
        );
        assert!(
            !video_fits(lib, cap, video),
            "admitted over the written bytes"
        );
        release.store(true, Ordering::SeqCst);
        let o = lib.offline.get().unwrap();
        assert!(o.downloader.wait_idle(Duration::from_secs(20)));
        // Landed: the bytes are the finished track's, once.
        assert_eq!(lib.music_in_progress_bytes(), Some(0));
        assert_eq!(lib.offline_summary().unwrap().used_bytes, total);
    }

    /// A download cancelled mid-body keeps its `.part` and drops its
    /// reservation: the kept bytes still count against the cap.
    #[test]
    fn a_video_is_refused_after_a_music_download_is_cancelled_with_its_part_kept() {
        use crate::prefetch::FREE_CHECK_BYTES;
        use crate::testserver::Script;
        let size = usize::try_from(FREE_CHECK_BYTES * 2).unwrap();
        let hold_at = usize::try_from(FREE_CHECK_BYTES / 2).unwrap();
        let (script, release, reached) = Script::default()
            .file("/audio/1", vec![7u8; size])
            .file("/audio/2", vec![1u8; 1000])
            .hold_after(hold_at);
        let rig = held_rig("cancelled", script);
        let lib = &rig.lib;
        lib.prefetch(&["track/1".to_owned()]);
        wait_until("the server holding", || reached.load(Ordering::SeqCst));
        wait_until("bytes written", || lib.music_in_progress_bytes() > Some(0));
        // Another wish replaces it: track/1 is cancelled at its next chunk.
        lib.prefetch(&["track/2".to_owned()]);
        release.store(true, Ordering::SeqCst);
        let o = lib.offline.get().unwrap();
        assert!(o.downloader.wait_idle(Duration::from_secs(20)));
        assert_eq!(
            lib.music_outstanding_bytes(),
            0,
            "a reservation outlived its job"
        );
        let kept = lib.music_in_progress_bytes().unwrap();
        assert!(kept > 0, "the cancelled download's part is not counted");
        let used = lib.offline_summary().unwrap().used_bytes;
        // Room for a video beside the finished tracks only, not the part.
        let video = 1 << 20;
        let cap = used + video + 1;
        assert!(
            !video_fits(lib, cap, video),
            "admitted over a kept part of {kept}"
        );
    }

    #[test]
    fn restored_pins_wait_for_the_first_network_report() {
        let dir = std::env::temp_dir().join(format!("pharos-lib-pins-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let c = Cache::open(&dir.join("cache"), 1 << 20).unwrap();
            c.pin("album/1", &["track/1".to_owned(), "track/2".to_owned()]);
        }
        let lib = Library::connect_with(&dead_server(), &dir.join("token"), quick()).unwrap();
        lib.enable_cache(&dir.join("cache"), 1 << 20).unwrap();
        let o = lib.offline.get().unwrap();
        assert_eq!(o.downloader.pending(), 0, "network state not known yet");
        lib.set_online(false);
        assert_eq!(o.downloader.pending(), 2, "queued, but held while offline");
        assert!(!lib.is_online());
        lib.set_online(false);
        assert_eq!(o.downloader.pending(), 2, "resumed once, not per report");
    }

    #[test]
    fn a_poller_that_queued_its_approval_is_not_replaced_before_it_is_consumed() {
        let root = test_root("approved-pending");
        let (mut w, _, _) = worker(&root);
        let (events, _rx) = unbounded_channel::<(u64, Event)>();
        let (rt, local) = local_rt();
        local.block_on(&rt, async {
            w.start_sign_in(&events);
            let polling_as = w.qc_gen;
            // The poller has queued its approval and returned.
            w.qc_approved.store(true, Ordering::SeqCst);
            if let Some(h) = w.qc.take() {
                h.abort();
                let _ = h.await;
            }
            w.start_sign_in(&events);
            assert_eq!(w.qc_gen, polling_as, "its approval stays current");
            assert!(w.qc.is_none(), "no second poller over it");
            w.stop_sign_in();
            w.start_sign_in(&events);
            assert!(w.qc.is_some(), "a sign-out clears the guard");
        });
    }

    #[test]
    fn a_stream_lookup_before_sign_in_is_retried_not_failed() {
        let dir = std::env::temp_dir().join(format!("pharos-lib-nosign-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let lib = Library::connect_with(&dead_server(), &dir.join("token"), quick()).unwrap();
        let got = resolve_stream(&lib.tx, &lib.timeouts, "track/1");
        assert!(matches!(got, Err(ResolveError::Transient(_))), "{got:?}");
    }
}
