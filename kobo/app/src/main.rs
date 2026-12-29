//! Pharos on a Kobo (spec 047, ADR-0136).
//!
//! Signs in to the owner's pharos with a Quick Connect code, shows a home
//! screen with what the owner was last listening to and reading (V1445) and a
//! section for each kind of library the owner can see, lists
//! the albums and audiobooks in one, and plays a track through the runtime's Bluetooth audio, telling
//! pharos where the listener is so any other device can carry on.
//!
//! The server is the one the owner typed on the address screen and the app
//! saved, else the one the package was built with (`PHAROS_KOBO_SERVER`, which
//! may be left empty), else none: no address is compiled in as a fallback, and
//! with none the app asks (spec 051 FR-901, ADR-0171). Change server in the
//! home menu forgets the account, the server and what was downloaded from it,
//! and asks again.

mod about;
mod api;
mod books;
mod filters;
mod letters;
mod place_sync;
mod reading;
mod search;
mod shelf;
mod sync;

use api::{Account, Cover, CoverCache, Entry, Kind, Page, Report, Resumed, Section};
use kobo_sdk::audio::{AudioMetadata, AudioPlayer};
use kobo_sdk::keyboard::{TextEntry, Typing};
use kobo_sdk::prelude::*;
use kobo_sdk::{
    BannerLevel, Glyph, Header, LogLevel, PictureHandle, Position, Task, TaskError, TaskId,
    TaskOutcome, TilePicture, TileShape, TileState, MAX_TASKS_IN_FLIGHT,
};
use reading::{Leave, Reading};
use shelf::Shelf;
use std::process::ExitCode;

/// The server this package was built for, if any. An empty value is the
/// same as none, so a build can say "ask" by naming nothing.
const BUILD_SERVER: Option<&str> = match option_env!("PHAROS_KOBO_SERVER") {
    Some(server) if !server.is_empty() => Some(server),
    _ => None,
};
const VERSION: &str = env!("CARGO_PKG_VERSION");
const ACCOUNT_KEY: &str = "account";
/// The server the owner typed, kept in the app's store.
const SERVER_KEY: &str = "server";
/// [`SERVER_KEY`]'s value while a server change waits for an address: the
/// next start asks, and never falls back to the build's server.
const ASK_SERVER: &str = "ask";
/// What opens the address field, and the button that uses the build's server.
const TYPE_SERVER: &str = "type-server";
const EDIT_SERVER: &str = "edit-server";
const USE_BUILD_SERVER: &str = "use-build-server";
const HOME_MENU: &str = "home-menu";
const POLL_SECONDS: u32 = 3;
/// How often a playing track's place is sent while nobody touches anything.
const REPORT_SECONDS: u32 = 30;
/// How long a screen waits for what it shows to arrive before it is drawn
/// with what has, so a slow server still shows something.
const DRAW_WAIT_SECONDS: u32 = 2;
const MAX_JSON: u32 = 512 * 1024;
/// How wide the cover is on an album's masthead, in millimetres: about what
/// a tile is on the smallest reader, so the picture already held fits.
const HERO_COVER_MM: u16 = 26;
/// The most rows of a shelf that are fetched. A shelf loads whole, in blocks
/// of [`api::PAGE`], because pharos cannot filter audiobooks from music on
/// its side; this stops a huge library from being read forever.
const MAX_SHELF: usize = 2_000;
/// The largest cover reply taken. A cover is sized to a tile, so this is
/// many times what one needs.
const MAX_COVER: u32 = 1024 * 1024;
/// How many covers are fetched at once. The runtime runs four tasks in all,
/// and the sign-in poll, the playing report and the player need the rest.
const MAX_COVER_TASKS: usize = 2;
/// The fewest covers held. The runtime keeps every picture until told
/// otherwise, so the held covers are bounded to a few pages of tiles: at
/// least this, or three pages when a panel shows more than a few tiles.
const MIN_COVERS: usize = 24;
/// What the home screen's covers are held under, ahead of the item's id. Its
/// tiles are square, as small as a tile comes, so both recent rows and the
/// libraries share one panel; held apart, a cover sized for them never
/// stands in on a shelf or the book grid, whose tiles are bigger.
const HOME_COVER: &str = "home/";

#[derive(Debug)]
enum View {
    /// Reading the saved account, before anything is known.
    Opening,
    /// Asking for the server's address: with no server, or after Change
    /// server. `problem` is why the last address was refused.
    Address {
        problem: Option<&'static str>,
    },
    /// Asking whether to change server, which signs out and forgets the
    /// downloads.
    ConfirmServer,
    /// Changing server: waiting for the reader's storage.
    ChangingServer,
    /// Asking for, or showing, a Quick Connect code.
    SignIn {
        code: Option<String>,
    },
    /// What the owner was last listening to and reading, then the sections:
    /// one for each kind of library the owner can see.
    Home,
    /// A shelf of albums or audiobooks.
    Library(Kind),
    /// The ebook list and the reader.
    Books,
    Album(Entry),
    Player,
    Problem(String),
}

/// A server change under way (FR-901). Each step waits for the reader's
/// storage to confirm the last, so a restart never pairs a saved account
/// with a server it was not signed in to (review findings 5080808564,
/// 5080808572). Nothing is removed until the change itself is saved: a
/// restart part way through asks for an address again, and keeping one
/// takes up the cleanup where it stopped (review finding 5081309925).
#[derive(Clone, Debug, PartialEq, Eq)]
enum Change {
    /// Saving the change: the account cleared and the server marked as
    /// asked for. Nothing is removed yet.
    Marking { account: bool, server: bool },
    /// Keeping a chosen server: reading the download index first, so the
    /// books of whatever server came before go, with their sync records
    /// (review findings 5080808577, 5081309921).
    Index { server: String },
    /// Waiting for the emptied download index to be kept.
    Emptying { server: String, write: u64 },
    /// The account cleared again, then the address saved.
    Committing { server: String, account: bool },
}

/// Why a chosen server was not kept when the download index could not be
/// read: its books cannot be told apart, so they cannot be removed, and
/// they are not left for the next server to judge (review finding
/// 5081309930).
const INDEX_UNREADABLE: &str =
    "Your downloaded books could not be read, so they could not be removed. The server was not changed.";

/// What a network task was for.
#[derive(Clone, Debug)]
enum Work {
    Initiate,
    Wait {
        secret: String,
    },
    Poll {
        secret: String,
    },
    Finish,
    Views,
    /// The part-played tracks, for the home screen's Continue listening row.
    Listening,
    /// Pharos's description of one album in that row.
    ListeningAlbum {
        id: String,
    },
    /// One block of a shelf's albums, from `start` rows into the listing.
    Shelf {
        kind: Kind,
        start: usize,
    },
    /// The cover of one album.
    Cover {
        id: String,
    },
    /// One block of an album's tracks, from `start`.
    Tracks {
        album: String,
        start: usize,
    },
    Report(Report),
    ReportTimer,
    /// A screen's wait for what it shows, ended by the first draw.
    DrawWait,
    /// The one sleep that counts down to the soonest cover waiting to be
    /// asked for again (V1453); `seconds` is how long it was asked to sleep.
    CoverRetry {
        seconds: u32,
    },
}

struct Playing {
    player: AudioPlayer,
    /// The album the track belongs to, whose cover the player shows.
    album: Entry,
    track: String,
    /// Where the track is in the album's tracks, for the one after it.
    index: usize,
    sound_reported: bool,
    /// Its end was handled, so a later poll of the finished player does
    /// not handle it again.
    ended: bool,
    /// The track queued to follow on the open stream, as it was when
    /// queued: the reports of a hand-over name it, whatever album is open
    /// by then.
    queued: Option<Queued>,
}

/// A track queued behind the playing one (ADR 0162).
struct Queued {
    id: String,
    index: usize,
    /// Where the playing track ends, for its stopped report.
    after_ends_ms: u64,
}

/// Where a track ends, for the report that it stopped: its length when
/// known.
fn entry_end_ms(entry: Option<&Entry>) -> u64 {
    entry.and_then(|entry| entry.runtime_ms).unwrap_or(0)
}

/// What follows a track that played to its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AfterTrack {
    /// Play the album's track at this index.
    Next(usize),
    /// Stop: the reason, stable for log queries.
    Stop(&'static str),
}

/// The track after `index` when the album it came from is still the one
/// whose tracks are loaded (`open`) and has one; `loaded` tracks of `total`.
fn after_track(open: bool, index: usize, loaded: usize, total: usize) -> AfterTrack {
    let next = index + 1;
    if !open {
        AfterTrack::Stop("album_closed")
    } else if next < loaded {
        AfterTrack::Next(next)
    } else if next < total {
        AfterTrack::Stop("not_loaded")
    } else {
        AfterTrack::Stop("last_track")
    }
}

#[allow(clippy::struct_excessive_bools)] // independent flags, each documented
struct Pharos {
    view: View,
    /// The server in use: the saved one, else the build's, else none.
    server: Option<String>,
    /// Whether `server` was set before start, so there is no saved one to read.
    server_known: bool,
    /// The address field.
    entry: TextEntry,
    /// A server change, or a chosen server's commit, waiting on the store.
    changing: Option<Change>,
    account: Option<Account>,
    tasks: Vec<(TaskId, Work)>,
    /// The sections, once pharos has said which libraries there are.
    sections: Option<Vec<Section>>,
    /// The kind of album the shelf holds, which is the one last opened.
    kind: Kind,
    /// The albums of that kind loaded so far.
    shelf: Shelf<Entry>,
    covers: CoverCache,
    /// The screen last handed to the runtime, so a task that changes nothing
    /// on it does not make the runtime draw the whole panel again.
    shown: Option<Screen>,
    tracks: Page,
    page: usize,
    /// The album whose tracks are loaded, for Back from the player.
    album: Option<Entry>,
    /// The page of the open album's description on show in place of its
    /// tracks, if it is.
    about: Option<usize>,
    playing: Option<Playing>,
    report_timer: Option<TaskId>,
    /// The [`Work::DrawWait`] running, which holds one of the runtime's few
    /// task slots until it is cancelled.
    draw_wait: Option<TaskId>,
    /// The [`Work::CoverRetry`] running, if a cover on show waits to retry.
    cover_retry: Option<TaskId>,
    reading: Reading,
    /// The albums and audiobooks the owner stopped part-way through, newest
    /// first (V1445).
    listening: Vec<Resumed>,
    /// The track to carry on from, and where, once the open album's tracks
    /// arrive: set when the album was opened from Continue listening.
    resume_at: Option<(String, u64)>,
    /// Whether that track plays as soon as it has loaded: a hold on the tile
    /// or the Resume button, not the tap that only opened the album.
    resume_now: bool,
    /// Whether the open album came from the home screen, which Back returns to.
    album_from_home: bool,
    /// Whether the home screen's top-right menu, which holds Sign out and Change server, is open.
    home_menu_open: bool,
    /// The field a shelf's Search opens on the reader's keyboard (V1588).
    search_entry: TextEntry,
    /// What the shelf showing was searched for, when it is a search's results.
    search: Option<String>,
    /// The whole shelf, kept while a search's results show in its place, so
    /// Back finds it as it was.
    unsearched: Option<Shelf<Entry>>,
    /// The search's results are what was loaded here: the reader was offline.
    search_offline: bool,
}

impl Default for Pharos {
    fn default() -> Self {
        Self {
            view: View::Opening,
            server: None,
            server_known: false,
            entry: TextEntry::new().address().opened_by(TYPE_SERVER),
            changing: None,
            account: None,
            tasks: Vec::new(),
            sections: None,
            kind: Kind::Music,
            shelf: Shelf::default(),
            covers: CoverCache::new(MIN_COVERS),
            shown: None,
            tracks: Page::default(),
            page: 0,
            album: None,
            about: None,
            playing: None,
            report_timer: None,
            draw_wait: None,
            cover_retry: None,
            reading: Reading::new("", VERSION),
            listening: Vec::new(),
            resume_at: None,
            resume_now: false,
            album_from_home: false,
            home_menu_open: false,
            search_entry: TextEntry::new().opened_by("search"),
            search: None,
            unsearched: None,
            search_offline: false,
        }
    }
}

impl Pharos {
    fn header(&self) -> Vec<Header> {
        let token = self.account.as_ref().map(|account| account.token.as_str());
        vec![Header::new(
            "X-Emby-Authorization",
            api::client_header_value(VERSION, token),
        )]
    }

    fn track(&mut self, context: &mut Context, task: Option<TaskId>, work: Work) {
        if let Some(task) = task {
            self.tasks.push((task, work));
        } else {
            context.log(
                LogLevel::Info,
                format!("pharos: task not queued: {}", work_label(&work)),
            );
        }
    }

    fn fetch(&mut self, context: &mut Context, url: String, work: Work) {
        let task = context.spawn(Task::Fetch {
            url,
            offset: 0,
            max_bytes: MAX_JSON,
            credential: None,
            headers: self.header(),
        });
        self.track(context, task, work);
    }

    fn post(
        &mut self,
        context: &mut Context,
        url: String,
        body: String,
        work: Work,
    ) -> Option<TaskId> {
        let task = context.spawn(Task::Post {
            url,
            body,
            content_type: "application/json".to_owned(),
            credential: None,
            headers: self.header(),
            max_bytes: MAX_JSON,
        });
        self.track(context, task, work);
        task
    }

    fn sleep(&mut self, context: &mut Context, seconds: u32, work: Work) -> Option<TaskId> {
        let task = context.spawn(Task::Sleep { seconds });
        self.track(context, task, work);
        task
    }

    /// The server in use, or nothing before one is chosen, when no request
    /// is made.
    fn server(&self) -> &str {
        self.server.as_deref().unwrap_or_default()
    }

    /// Takes `server` as the one in use.
    fn use_server(&mut self, server: String) {
        self.reading.set_server(&server);
        self.server = Some(server);
    }

    /// The address screen, with nothing typed yet.
    fn ask_server(&mut self, context: &mut Context, problem: Option<&'static str>) {
        self.entry.close();
        self.view = View::Address { problem };
        self.show(context);
    }

    /// What the owner typed: taken and saved, then on to signing in, or
    /// refused with the reason and the text back in the field to correct.
    fn typed_server(&mut self, context: &mut Context, text: &str) {
        match api::server_address(text) {
            Ok(server) => {
                context.log(LogLevel::Info, "pharos: server address taken");
                self.commit_server(context, server);
            }
            Err(reason) => {
                context.log(
                    LogLevel::Info,
                    format!("pharos: server address refused: {reason}"),
                );
                self.view = View::Address {
                    problem: Some(reason),
                };
                self.entry.open_with(text);
            }
        }
    }

    /// Keeps `server` as the one chosen. The downloads of whatever server
    /// came before go first (a legacy reader's too, review finding
    /// 5081309921), once the store has kept the emptied index; then the
    /// saved account, and only once the store confirms that is the address
    /// saved, so no account is ever read against a server it did not sign
    /// in to (review finding 5080808564: a legacy reader can hold an
    /// account with no server).
    fn commit_server(&mut self, context: &mut Context, server: String) {
        self.entry.close();
        self.view = View::ChangingServer;
        // An index that could not be read is read again: a try after the
        // reader's storage recovers goes on without a restart (review
        // finding 5081772515), and a second failure holds the change again.
        let reread = self.reading.reload_blocked_index(context);
        if self.reading.index_settled() && !reread {
            self.index_read_for(context, server);
            return;
        }
        self.changing = Some(Change::Index { server });
        self.reading.load_index(context);
        self.show(context);
    }

    /// The download index read for keeping `server`: its books go, or the
    /// change holds on the address screen when it could not be read.
    fn index_read_for(&mut self, context: &mut Context, server: String) {
        match self.reading.forget_downloads(context) {
            reading::Forgot::Writing(write) => {
                self.changing = Some(Change::Emptying { server, write });
            }
            forgot @ (reading::Forgot::Unreadable | reading::Forgot::Unwritable) => {
                context.log(
                    LogLevel::Warn,
                    format!("pharos: server change held outcome={forgot:?} step=downloads"),
                );
                self.changing = None;
                self.view = View::Address {
                    problem: Some(INDEX_UNREADABLE),
                };
            }
        }
        self.show(context);
    }

    /// The store's answer to the emptied download index; `false` when no
    /// change waits on it.
    fn index_emptied(&mut self, context: &mut Context, result: &StoreResult) -> bool {
        let Some(Change::Emptying { server, write }) = self.changing.clone() else {
            return false;
        };
        let saved = matches!(result, StoreResult::Saved { .. });
        context.log(
            LogLevel::Info,
            format!(
                "pharos: server change step key={} saved={saved} write={write}",
                books::KEY
            ),
        );
        if self.reading.write_landed(write) {
            self.changing = Some(Change::Committing {
                server,
                account: false,
            });
            context.store().save(ACCOUNT_KEY, Vec::new());
        } else if !saved {
            self.changing = None;
            self.view = View::Address {
                problem: Some("The reader could not remove the old server's books. Try again."),
            };
        }
        self.show(context);
        true
    }

    /// A store answer to a step of [`Change`]; `false` when none waits on it.
    fn change_saved(&mut self, context: &mut Context, key: &str, result: &StoreResult) -> bool {
        if key != ACCOUNT_KEY && key != SERVER_KEY {
            return false;
        }
        let Some(change) = self.changing.clone() else {
            return false;
        };
        let saved = matches!(result, StoreResult::Saved { .. });
        context.log(
            LogLevel::Info,
            format!("pharos: server change step key={key} saved={saved} result={result:?}"),
        );
        match change {
            Change::Index { .. } | Change::Emptying { .. } => return false,
            Change::Marking { .. } if !saved => {
                self.changing = None;
                self.problem(
                    "The server was not changed: the reader could not save it. Try again.",
                );
            }
            Change::Marking { account, server } => {
                let (account, server) =
                    (account || key == ACCOUNT_KEY, server || key == SERVER_KEY);
                if account && server {
                    self.changing = None;
                    self.server = None;
                    self.reading.set_server("");
                    context.log(LogLevel::Info, "pharos: server change cleared, asking");
                    self.ask_server(context, None);
                    return true;
                }
                self.changing = Some(Change::Marking { account, server });
            }
            Change::Committing { .. } if !saved => {
                self.changing = None;
                self.view = View::Address {
                    problem: Some("The reader could not keep the address. Try again."),
                };
            }
            Change::Committing { server, .. } if key == ACCOUNT_KEY => {
                context
                    .store()
                    .save(SERVER_KEY, server.clone().into_bytes());
                self.changing = Some(Change::Committing {
                    server,
                    account: true,
                });
            }
            Change::Committing { server, account } => {
                if !account {
                    return true;
                }
                self.changing = None;
                self.use_server(server);
                self.sign_in(context);
            }
        }
        self.show(context);
        true
    }

    /// What follows once the saved server, if any, has been read.
    fn server_read(&mut self, context: &mut Context, saved: Option<&[u8]>) {
        let text = saved.and_then(|bytes| std::str::from_utf8(bytes).ok());
        // A change that stopped before an address was kept asks again,
        // rather than going back to the build's server.
        if text == Some(ASK_SERVER) {
            context.log(LogLevel::Info, "pharos: server change pending, asking");
            self.view = View::Address { problem: None };
            self.show(context);
            return;
        }
        let saved = text.and_then(|text| api::server_address(text).ok());
        let source = if saved.is_some() { "saved" } else { "build" };
        if let Some(server) =
            saved.or_else(|| BUILD_SERVER.and_then(|build| api::server_address(build).ok()))
        {
            context.log(LogLevel::Info, format!("pharos: server from {source}"));
            self.use_server(server);
            context.store().load(ACCOUNT_KEY);
        } else {
            context.log(LogLevel::Info, "pharos: no server, asking");
            self.view = View::Address { problem: None };
            self.show(context);
        }
    }

    fn sign_in(&mut self, context: &mut Context) {
        self.view = View::SignIn { code: None };
        let sent = self.post(
            context,
            api::initiate_url(self.server()),
            String::new(),
            Work::Initiate,
        );
        // The runtime holds only a few requests at once (detached reports
        // among them): a refused one is said, with Try again, rather than
        // left as a code screen with nothing on its way (review body
        // finding). Nothing else is cancelled to make room.
        if sent.is_none() {
            context.log(
                LogLevel::Warn,
                "pharos: sign-in outcome=not_sent reason=no_task_slot",
            );
            self.problem("The reader is busy. Try again in a moment.");
        }
    }

    fn sign_out(&mut self, context: &mut Context) {
        self.forget_account(context);
        self.sign_in(context);
    }

    /// Changes server, once confirmed: stops playing, signs out and asks
    /// for an address. The change itself is saved first: the saved account
    /// cleared and the server marked as asked for, and the address screen
    /// shows only once the store has confirmed both (5080808572). Nothing
    /// is removed here: the old server's downloads go when the next address
    /// is kept ([`Self::commit_server`]), so a restart part way through
    /// loses nothing it has not also unmarked (review finding 5081309925).
    fn change_server(&mut self, context: &mut Context) {
        context.log(LogLevel::Info, "pharos: changing server");
        // The last play report goes before the old server's work stops, so
        // it is detached with the rest (review finding 5079671841).
        self.stop_playing(context);
        self.cancel_server_work(context);
        self.drop_account(context);
        self.view = View::ChangingServer;
        self.changing = Some(Change::Marking {
            account: false,
            server: false,
        });
        context.store().save(ACCOUNT_KEY, Vec::new());
        context
            .store()
            .save(SERVER_KEY, ASK_SERVER.as_bytes().to_vec());
        self.show(context);
    }

    /// Stops every request still on its way to the server being left, and
    /// the waits that would send more (review finding 5079671841): a reply that
    /// came back after the change would act for the old server. The last
    /// play report, sent as playback stopped, still goes, but detached: its
    /// answer is no longer looked at, so an old server's 401 cannot sign out
    /// the account signed in after it (review 2 of 5079671841).
    fn cancel_server_work(&mut self, context: &mut Context) {
        let mut cancelled = 0usize;
        let mut detached = 0usize;
        let held = std::mem::take(&mut self.tasks);
        for (task, work) in held {
            if matches!(work, Work::Report(_)) {
                detached += 1;
                continue;
            }
            if matches!(work, Work::DrawWait) {
                self.tasks.push((task, work));
                continue;
            }
            context.cancel(task);
            cancelled += 1;
            if self.report_timer == Some(task) {
                self.report_timer = None;
            }
            if self.cover_retry == Some(task) {
                self.cover_retry = None;
            }
        }
        context.log(
            LogLevel::Info,
            format!("pharos: server change cancelled={cancelled} detached_reports={detached}"),
        );
    }

    /// Change server from before a sign-in (the problem screen, or the
    /// sign-in screens, review finding 5079671834): asked first, as from
    /// home, since it removes this reader's downloads too.
    /// The sign-in's requests stop as the question opens, so a code that
    /// comes back while it shows cannot leave it (review finding
    /// 5081309928); keeping the server signs in again.
    fn edit_server(&mut self, context: &mut Context) {
        context.log(LogLevel::Info, "pharos: server change asked before sign-in");
        self.cancel_server_work(context);
        self.view = View::ConfirmServer;
    }

    fn forget_account(&mut self, context: &mut Context) {
        self.drop_account(context);
        context.store().forget(ACCOUNT_KEY);
    }

    /// Forgets the signed-in account here, leaving the saved one to the
    /// caller.
    fn drop_account(&mut self, context: &mut Context) {
        self.stop_playing(context);
        self.account = None;
        self.sections = None;
        self.listening.clear();
        self.resume_at = None;
        self.resume_now = false;
        self.album_from_home = false;
        self.shelf.clear();
        self.drop_covers(context);
        self.reading.reset(context);
    }

    fn load_views(&mut self, context: &mut Context) {
        let Some(account) = &self.account else {
            return;
        };
        let url = api::views_url(self.server(), account);
        let account = account.clone();
        self.view = View::Home;
        self.sections = None;
        self.fetch(context, url, Work::Views);
        self.reading.prepare(context, &account);
        self.go_home(context);
    }

    /// Shows the home screen, asking pharos again what was played last, so
    /// a track listened to here, or anywhere else, comes first.
    fn go_home(&mut self, context: &mut Context) {
        self.view = View::Home;
        let Some(account) = &self.account else {
            return;
        };
        if self
            .tasks
            .iter()
            .any(|(_, work)| matches!(work, Work::Listening))
        {
            return;
        }
        let url = api::resume_audio_url(self.server(), account);
        self.fetch(context, url, Work::Listening);
        self.reading.fetch_known(context);
    }

    /// How many tiles one row of the home screen holds.
    fn home_columns(context: &Context) -> usize {
        let metrics = context.metrics();
        let margin = metrics.screen_margin();
        metrics
            .grid_columns_for_width(TileShape::Square, metrics.width - 2 * margin)
            .max(1)
    }

    /// Takes the part-played albums. An album already described keeps its
    /// description; the rest on show are described one at a time.
    fn listening_arrived(&mut self, context: &mut Context, bytes: &[u8]) {
        let Some(mut resumed) = api::parse_resumed(bytes) else {
            context.log(LogLevel::Info, "pharos: resume list unreadable");
            return;
        };
        for fresh in &mut resumed {
            if let Some(known) = self
                .listening
                .iter()
                .find(|known| known.described && known.album.id == fresh.album.id)
            {
                fresh.album = known.album.clone();
                fresh.described = true;
            }
        }
        context.log(
            LogLevel::Info,
            format!("pharos: home listening albums={}", resumed.len()),
        );
        self.listening = resumed;
        self.describe_next(context);
    }

    /// Asks pharos about the albums on the home screen that only their
    /// tracks have named, for each one's cover and whether it is an
    /// audiobook: two at a time, so the row settles in one round rather
    /// than one album after another, and covers still find a free slot.
    fn describe_next(&mut self, context: &mut Context) {
        const AT_ONCE: usize = 2;
        let Some(account) = self.account.clone() else {
            return;
        };
        let asking: Vec<String> = self
            .tasks
            .iter()
            .filter_map(|(_, work)| match work {
                Work::ListeningAlbum { id } => Some(id.clone()),
                _ => None,
            })
            .collect();
        let next: Vec<String> = self
            .listening
            .iter()
            .take(Self::home_columns(context))
            .filter(|resumed| !resumed.described && !asking.contains(&resumed.album.id))
            .map(|resumed| resumed.album.id.clone())
            .take(AT_ONCE.saturating_sub(asking.len()))
            .collect();
        for id in next {
            let url = api::item_url(self.server(), &account, &id);
            self.fetch(context, url, Work::ListeningAlbum { id });
        }
    }

    /// Settles one album of the row: described when pharos answered, as the
    /// track named it when it did not.
    fn album_described(&mut self, context: &mut Context, id: &str, album: Option<Entry>) {
        if let Some(resumed) = self
            .listening
            .iter_mut()
            .find(|resumed| resumed.album.id == id)
        {
            if let Some(album) = album.filter(|album| album.id == id) {
                resumed.album = album;
            }
            resumed.described = true;
        }
        self.describe_next(context);
    }

    /// Lets go of every cover and stops the ones on their way.
    fn drop_covers(&mut self, context: &mut Context) {
        let covering: Vec<TaskId> = self
            .tasks
            .iter()
            .filter(|(_, work)| matches!(work, Work::Cover { .. }))
            .map(|(task, _)| *task)
            .collect();
        for task in covering {
            context.cancel(task);
            self.tasks.retain(|(id, _)| *id != task);
        }
        for handle in self.covers.clear() {
            context.drop_picture(PictureHandle(handle));
        }
    }

    /// The tile shape a kind's shelf is drawn in.
    fn shape(kind: Kind) -> TileShape {
        if kind.portrait() {
            TileShape::Portrait
        } else {
            TileShape::Square
        }
    }

    /// The pixel size the cover held as `key` is asked for and fitted to:
    /// the tile it fills. A home screen cover fills a square tile wherever
    /// the reader has gone by the time it comes.
    fn cover_size(&self, context: &Context, key: &str) -> (u32, u32) {
        let metrics = context.metrics();
        let kind = if key.starts_with(HOME_COVER) {
            Kind::Music
        } else {
            self.cover_kind()
        };
        let shape = Self::shape(kind);
        let margin = metrics.screen_margin();
        let columns = metrics.grid_columns_for_width(shape, metrics.width - 2 * margin);
        api::cover_px(
            metrics.width,
            margin,
            metrics.tenth_mm(20),
            columns,
            kind.portrait(),
        )
    }

    /// The kind whose tiles the covers on show fill: the ebook list's while
    /// it shows, else the shelf's.
    fn cover_kind(&self) -> Kind {
        if matches!(self.view, View::Books) {
            Kind::Books
        } else {
            self.kind
        }
    }

    /// The cover for `id`, once the runtime holds it.
    fn cover_of(&self, id: &str) -> Option<TilePicture> {
        match self.covers.state(id)? {
            Cover::Ready {
                handle,
                width,
                height,
            } => Some(TilePicture::new(PictureHandle(handle), width, height)),
            Cover::Loading | Cover::Failed | Cover::Waiting { .. } => None,
        }
    }

    /// The covers worth having now: those on the page showing and the next
    /// one, as `(album id, cover tag)`. An album with no cover tag has none.
    fn wanted_covers(&self, context: &Context) -> (Vec<(String, String)>, usize) {
        let tagged = Shelf::<Entry>::tagged;
        let shelf_covers = || {
            let wanted: Vec<(String, String)> = self
                .shelf
                .wanted(context)
                .into_iter()
                .filter_map(tagged)
                .collect();
            (wanted, self.shelf.per_page(context))
        };
        let (mut wanted, per_page) = match &self.view {
            // The shelf stays behind an open album, so its covers on the way
            // keep coming, after the album's own: Back finds them drawn
            // instead of asking for them again.
            View::Album(album) => {
                let (behind, per_page) = shelf_covers();
                let own = tagged(album);
                let wanted = own
                    .clone()
                    .into_iter()
                    .chain(
                        behind
                            .into_iter()
                            .filter(|cover| own.as_ref() != Some(cover)),
                    )
                    .collect();
                (wanted, per_page)
            }
            View::Library(_) => shelf_covers(),
            View::Home => {
                let wanted: Vec<(String, String)> = self
                    .home_covers(context)
                    .into_iter()
                    .filter_map(|(id, tag)| Some((id, tag?)))
                    .collect();
                let count = wanted.len();
                (wanted, count)
            }
            View::Books => (
                self.reading.wanted_covers(context),
                self.reading.per_page(context),
            ),
            _ => (Vec::new(), 0),
        };
        // The player keeps showing its cover whatever else is on screen.
        if let Some(cover) = self
            .playing
            .as_ref()
            .and_then(|playing| tagged(&playing.album))
        {
            if !wanted.contains(&cover) {
                wanted.push(cover);
            }
        }
        (wanted, per_page)
    }

    /// Brings the covers in line with what is showing: keeps those still
    /// wanted, stops those no longer wanted, and starts the next few.
    fn refresh_covers(&mut self, context: &mut Context) {
        let (wanted, per_page) = self.wanted_covers(context);
        self.covers.set_capacity(MIN_COVERS.max(per_page * 3));
        // What is on show and what is playing keep their covers, and so does
        // the home screen, so Back finds them drawn instead of drawing home
        // bare and again as they come back (B1458).
        let pinned = self
            .album
            .iter()
            .chain(self.playing.iter().map(|playing| &playing.album))
            .map(|album| album.id.clone())
            .chain(self.home_covers(context).into_iter().map(|(id, _)| id))
            .collect();
        self.covers.set_pinned(pinned);
        // Last wanted first, so the page showing is the newest and the last
        // to be pushed out.
        for (id, _) in wanted.iter().rev() {
            self.covers.touch(id);
        }
        let stale: Vec<(TaskId, String)> = self
            .tasks
            .iter()
            .filter_map(|(task, work)| match work {
                Work::Cover { id } if !wanted.iter().any(|(wanted, _)| wanted == id) => {
                    Some((*task, id.clone()))
                }
                _ => None,
            })
            .collect();
        for (task, id) in stale {
            context.cancel(task);
            self.tasks.retain(|(held, _)| *held != task);
            self.covers.release(&id);
        }
        let mut fetching = self
            .tasks
            .iter()
            .filter(|(_, work)| matches!(work, Work::Cover { .. }))
            .count();
        for (id, tag) in &wanted {
            let retry = self.covers.retry_due(id);
            if self.covers.state(id).is_some() && !retry {
                continue;
            }
            // Leave a task free for everything that is not a cover.
            if fetching >= MAX_COVER_TASKS || context.tasks_in_flight() + 1 >= MAX_TASKS_IN_FLIGHT {
                break;
            }
            let (width, height) = self.cover_size(context, id);
            let item = id.strip_prefix(HOME_COVER).unwrap_or(id);
            let url = api::image_url(self.server(), item, Some(tag), width, height);
            let Some(task) = context.spawn(Task::Fetch {
                url,
                offset: 0,
                max_bytes: MAX_COVER,
                credential: None,
                headers: self.header(),
            }) else {
                break;
            };
            self.tasks.push((task, Work::Cover { id: id.clone() }));
            if retry {
                self.covers.retried(id);
                context.log(LogLevel::Info, format!("pharos: cover {id} retrying"));
            }
            for handle in self.covers.begin(id) {
                context.drop_picture(PictureHandle(handle));
            }
            fetching += 1;
        }
        self.schedule_cover_retry(context, &wanted);
    }

    /// Keeps the one sleep that wakes the app when the soonest wanted cover
    /// waiting to retry is due. It holds a task slot only while some cover on
    /// show waits: it is cancelled when none does, and replaced when a cover
    /// needs an earlier wake than it gives. Not one sleep per cover.
    fn schedule_cover_retry(&mut self, context: &mut Context, wanted: &[(String, String)]) {
        let ids = || wanted.iter().map(|(id, _)| id.as_str());
        if let Some(task) = self.cover_retry {
            let remaining = self.covers.sleep_remaining().unwrap_or(0);
            let reason = match self.covers.next_not_due(ids()) {
                None if ids().all(|id| !self.covers.waiting(id)) => "no cover waits",
                Some(seconds) if seconds < remaining => "a cover is due sooner",
                _ => return,
            };
            // The clock does not move: the answer to the cancel carries no
            // time, so every cover keeps waiting its full delay.
            context.cancel(task);
            self.cover_retry = None;
            self.covers.sleep_ended();
            context.log(
                LogLevel::Info,
                format!("pharos: cover retry sleep cancelled: {reason}"),
            );
        }
        let Some(seconds) = self.covers.next_retry(ids()) else {
            return;
        };
        self.cover_retry = self.sleep(context, seconds, Work::CoverRetry { seconds });
        if self.cover_retry.is_some() {
            self.covers.sleep_started(seconds);
        }
    }

    /// Whether the home screen is still waiting on pharos: for its
    /// libraries, what was played last, a description of an album in it, or
    /// a cover it shows.
    fn home_loading(&self, context: &Context) -> bool {
        self.tasks.iter().any(|(_, work)| {
            matches!(
                work,
                Work::Views | Work::Listening | Work::ListeningAlbum { .. }
            )
        }) || self.reading.recent_loading()
            || self.page_covers_pending(context)
    }

    /// Whether the screen showing still waits on what it shows: the home
    /// screen on its rows and covers, a shelf on its first albums and the
    /// covers of the page showing, the book list on its blocks and the
    /// covers of the page showing.
    fn screen_loading(&self, context: &Context) -> bool {
        match self.view {
            View::Home => self.home_loading(context),
            View::Library(_) => self.shelf_loading(context),
            View::Books => self.reading.loading(context, &|id| self.cover_unready(id)),
            _ => false,
        }
    }

    /// Whether the shelf has nothing to show yet but is asking, or a cover
    /// on the page showing is still to come.
    fn shelf_loading(&self, context: &Context) -> bool {
        let asking = self
            .tasks
            .iter()
            .any(|(_, work)| matches!(work, Work::Shelf { .. }));
        self.shelf
            .loading(context, asking && self.shelf.entries.is_empty(), &|id| {
                self.cover_unready(id)
            })
    }

    /// Whether the cover held as `id` is asked for and not here yet, or not
    /// asked for yet. A cover that failed is not waited for.
    fn cover_unready(&self, id: &str) -> bool {
        matches!(self.covers.state(id), None | Some(Cover::Loading))
    }

    /// Whether a cover on the shelf page showing is still to come: asked
    /// for and not here yet, or not asked for yet. A cover that failed is
    /// not waited for.
    fn page_covers_pending(&self, context: &Context) -> bool {
        if matches!(self.view, View::Books) {
            return self
                .reading
                .covers_pending(context, &|id| self.cover_unready(id));
        }
        if matches!(self.view, View::Home) {
            return self
                .home_covers(context)
                .iter()
                .any(|(id, tag)| tag.is_some() && self.cover_unready(id));
        }
        if !matches!(self.view, View::Library(_)) {
            return false;
        }
        self.shelf
            .covers_pending(context, &|id| self.cover_unready(id))
    }

    /// Takes a cover that arrived: fits it to its tile, and hands it to the
    /// runtime in colour only when the panel can show colour.
    fn cover_arrived(&mut self, context: &mut Context, id: &str, bytes: &[u8]) {
        if self.covers.state(id) != Some(Cover::Loading) {
            return;
        }
        let (width, height) = self.cover_size(context, id);
        let colour = context.panel_shows_colour();
        let decoded = if colour {
            kobo_image::decode_colour(bytes)
        } else {
            kobo_image::decode(bytes)
        };
        // Fitted whole, not cropped to the tile: most audiobook art is square,
        // and filling a tall tile with it cut a third off its sides. The
        // runtime centres a picture that is not the tile's shape.
        let picture = match decoded.and_then(|picture| {
            picture.prepare(width, height, kobo_image::FitMode::ContainEnlarging)
        }) {
            Ok(picture) => picture,
            Err(error) => return self.cover_failed(context, id, &error.to_string()),
        };
        let (width, height) = (picture.width(), picture.height());
        let rgb = if colour {
            picture.colour().map(<[u8]>::to_vec)
        } else {
            None
        };
        let Some(handle) = self.covers.ready(id, width, height) else {
            return;
        };
        let shown = context.put_picture_shown(
            PictureHandle(handle),
            width,
            height,
            picture.into_grey(),
            rgb,
        );
        if shown.is_none() {
            self.cover_failed(context, id, "the runtime would not take the picture");
            return;
        }
        // A track started before its cover arrived picks it up now.
        let cover = self.cover_of(id);
        if let Some(playing) = self
            .playing
            .as_mut()
            .filter(|playing| playing.album.id == id)
        {
            playing.player.set_cover(cover);
        }
    }

    /// A cover that failed with `error`: one that may come right is asked
    /// for again after a wait that doubles (V1453), and the rest are skipped.
    fn cover_errored(&mut self, context: &mut Context, id: &str, error: TaskError) {
        let patience = match error {
            TaskError::RateLimited(seconds) => seconds,
            _ => 0,
        };
        if api::transient(error) {
            if let Some(seconds) = self.covers.retry_later(id, patience) {
                context.log(
                    LogLevel::Info,
                    format!("pharos: cover {id} retry in {seconds}s: {error:?}"),
                );
                return;
            }
        }
        self.cover_failed(context, id, &format!("{error:?}"));
    }

    /// A cover that cannot be had keeps its glyph. It is logged the first
    /// time only, and not asked for again while it stays held.
    fn cover_failed(&mut self, context: &mut Context, id: &str, why: &str) {
        if self.covers.failed(id) {
            context.log(LogLevel::Info, format!("pharos: cover {id} skipped: {why}"));
        }
    }

    /// Asks for the shelf's next block of albums, unless it has them all,
    /// one is on the way, or a page waits to be drawn: that wait holds a
    /// task slot, and the page's covers are wanted before the albums on
    /// pages not on show.
    fn more_shelf(&mut self, context: &mut Context) {
        let asking = self
            .tasks
            .iter()
            .any(|(_, work)| matches!(work, Work::Shelf { .. }));
        if self.shelf.is_done()
            || asking
            || self.draw_wait.is_some()
            || !matches!(self.view, View::Library(_))
        {
            return;
        }
        if let Some(library) = self.shelf_library() {
            let next = self.shelf.sent();
            self.load_shelf(context, &library, next);
        }
    }

    /// Opens a section: albums load into a shelf, books open the ebook list.
    fn open_section(&mut self, context: &mut Context, kind: Kind) {
        let Some(library) = self
            .sections
            .iter()
            .flatten()
            .find(|section| section.kind == kind)
            .map(|section| section.library.clone())
        else {
            return;
        };
        if !kind.is_albums() {
            if let Some(account) = &self.account {
                self.reading.open(context, account);
                self.view = View::Books;
            }
            return;
        }
        self.kind = kind;
        self.search = None;
        self.unsearched = None;
        self.search_offline = false;
        self.shelf.open(Self::shape(kind));
        self.view = View::Library(kind);
        self.load_shelf(context, &library, 0);
    }

    /// Shows the shelf's albums whose name or artist holds every word of
    /// what was typed, as the same grid (V1588). The whole shelf is kept
    /// for Back.
    fn start_search(&mut self, context: &mut Context, typed: &str) {
        let Some(term) = search::clean(typed) else {
            return;
        };
        let Some(library) = self.shelf_library() else {
            return;
        };
        let shape = Self::shape(self.kind);
        if self.unsearched.is_none() {
            self.unsearched = Some(std::mem::replace(&mut self.shelf, Shelf::new(shape)));
        }
        // A search still on its way is not wanted once another is typed.
        self.cancel_shelf_loads(context);
        self.shelf.open(shape);
        self.search = Some(term);
        self.search_offline = false;
        self.load_shelf(context, &library, 0);
    }

    /// Back on a shelf or an album: out of its About pages, the album to its
    /// shelf or home, a search's results to the whole shelf, a shelf home.
    fn back(&mut self, context: &mut Context) {
        match self.view {
            View::Album(_) if self.about.is_some() => self.about = None,
            View::Album(_) => {
                self.album = None;
                self.page = 0;
                self.resume_at = None;
                if std::mem::take(&mut self.album_from_home) {
                    self.go_home(context);
                } else {
                    self.view = View::Library(self.kind);
                }
            }
            View::Library(_) => {
                if !self.end_search(context) {
                    self.go_home(context);
                }
            }
            _ => {}
        }
    }

    /// Answers the shelf's search field. Whether the action was its.
    fn search_typed(&mut self, context: &mut Context, action: ActionId) -> bool {
        if !matches!(self.view, View::Library(_)) {
            return false;
        }
        let Some(typing) = self.search_entry.handle(action) else {
            return false;
        };
        if let Typing::Submitted(typed) = typing {
            self.start_search(context, &typed);
            self.refresh_covers(context);
            self.answer_input(context, action);
        } else {
            self.show(context);
        }
        true
    }

    /// Cancels every block of a shelf still on its way.
    fn cancel_shelf_loads(&mut self, context: &mut Context) {
        let asking: Vec<TaskId> = self
            .tasks
            .iter()
            .filter(|(_, work)| matches!(work, Work::Shelf { .. }))
            .map(|(task, _)| *task)
            .collect();
        for task in asking {
            context.cancel(task);
            self.tasks.retain(|(held, _)| *held != task);
        }
    }

    /// Back from a search's results: the whole shelf as it was. A block of
    /// the results still on its way is not wanted, and would otherwise hold
    /// the whole shelf back from loading.
    fn end_search(&mut self, context: &mut Context) -> bool {
        if self.search.take().is_none() {
            return false;
        }
        self.cancel_shelf_loads(context);
        self.search_offline = false;
        if let Some(whole) = self.unsearched.take() {
            self.shelf = whole;
        }
        true
    }

    /// Offline: the albums loaded here whose name or artist holds every
    /// word of the search, shown in its place with the offline notice.
    fn search_here(&mut self, context: &mut Context, error: TaskError) {
        let Some(term) = self.search.clone() else {
            return;
        };
        let found: Vec<Entry> = self
            .unsearched
            .iter()
            .flat_map(|whole| whole.entries.iter())
            .filter(|entry| search::matches(&term, &[&entry.name, &entry.by]))
            .cloned()
            .collect();
        let count = found.len();
        self.shelf.open(Self::shape(self.kind));
        self.shelf.take_block(0, count, count, found, MAX_SHELF);
        self.shelf.finish();
        self.search_offline = true;
        let kind = self.kind.label().to_ascii_lowercase();
        context.log(
            LogLevel::Info,
            search::log_line(
                &kind,
                &term,
                count,
                search::Outcome::Offline,
                &format!("task error {error:?}: searched {count} of what is loaded here"),
            ),
        );
    }

    fn load_shelf(&mut self, context: &mut Context, library: &str, start: usize) {
        let Some(account) = &self.account else {
            return;
        };
        let url = api::albums_url(
            self.server(),
            account,
            library,
            start,
            self.search.as_deref(),
        );
        let kind = self.kind;
        self.fetch(context, url, Work::Shelf { kind, start });
    }

    /// The library the open shelf is listed from.
    fn shelf_library(&self) -> Option<String> {
        self.sections
            .iter()
            .flatten()
            .find(|section| section.kind == self.kind)
            .map(|section| section.library.clone())
    }

    fn open_album(&mut self, context: &mut Context, album: Entry) {
        if self.account.is_none() {
            return;
        }
        self.tracks = Page::default();
        self.page = 0;
        self.about = None;
        self.resume_at = None;
        self.resume_now = false;
        self.album_from_home = false;
        self.album = Some(album.clone());
        self.load_tracks(context, album.id.clone(), 0);
        self.view = View::Album(album);
    }

    fn load_tracks(&mut self, context: &mut Context, album: String, start: usize) {
        let Some(account) = &self.account else {
            return;
        };
        let url = api::tracks_url(self.server(), account, &album, start);
        self.fetch(context, url, Work::Tracks { album, start });
    }

    fn play(&mut self, context: &mut Context, index: usize) {
        self.play_from(context, index, None);
    }

    /// Plays the track at `index`, from `at` when carrying on.
    fn play_from(&mut self, context: &mut Context, index: usize, at: Option<u64>) {
        let View::Album(album) = &self.view else {
            return;
        };
        let album = album.clone();
        self.play_track(context, &album, index, at);
        self.view = View::Player;
    }

    /// The track that played to its end hands over to the album's next one,
    /// leaving the screen as it is; or playback stops there, as before.
    fn track_ended(&mut self, context: &mut Context) {
        let Some(playing) = self.playing.as_mut() else {
            return;
        };
        if playing.ended {
            return;
        }
        playing.ended = true;
        let (track, index, album) = (playing.track.clone(), playing.index, playing.album.clone());
        let open = self.album.as_ref().is_some_and(|open| open.id == album.id);
        let verdict = after_track(open, index, self.tracks.entries.len(), self.tracks.total);
        match verdict {
            AfterTrack::Next(next) => {
                context.log(
                    LogLevel::Info,
                    format!("pharos: track ended track={track} verdict=next index={next}"),
                );
                self.play_track(context, &album, next, None);
            }
            AfterTrack::Stop(reason) => context.log(
                LogLevel::Info,
                format!("pharos: track ended track={track} verdict=stop reason={reason}"),
            ),
        }
    }

    /// The stream, title and metadata of the track at `index` of `album`,
    /// whose tracks are loaded, with its id.
    fn track_source(
        &self,
        album: &Entry,
        index: usize,
    ) -> Option<(String, String, AudioMetadata, String)> {
        let (entry, account) = (self.tracks.entries.get(index)?, self.account.as_ref()?);
        let url = api::stream_url(self.server(), account, &entry.id);
        let by = if entry.by.is_empty() {
            &album.by
        } else {
            &entry.by
        };
        let mut metadata = AudioMetadata::new(&entry.name);
        if !by.is_empty() {
            metadata = metadata.author(by);
        }
        Some((url, entry.name.clone(), metadata, entry.id.clone()))
    }

    /// Queues the track after the playing one on the player, so it follows
    /// with no gap (ADR 0162); nothing when none follows or one is queued
    /// already. Called as a track starts and as more of its album loads.
    fn queue_following(&mut self, context: &mut Context) {
        let Some(playing) = self.playing.as_ref() else {
            return;
        };
        if playing.queued.is_some() {
            return;
        }
        let (index, album, track) = (playing.index, playing.album.clone(), playing.track.clone());
        let open = self.album.as_ref().is_some_and(|open| open.id == album.id);
        let loaded = self.tracks.entries.len();
        let verdict = after_track(open, index, loaded, self.tracks.total);
        let skipped = |context: &mut Context, reason: &str| {
            context.log(
                LogLevel::Info,
                format!("pharos: gapless not queued track={track} reason={reason} loaded={loaded}"),
            );
        };
        let next = match verdict {
            AfterTrack::Next(next) => next,
            AfterTrack::Stop(reason) => return skipped(context, reason),
        };
        let Some((url, _, metadata, id)) = self.track_source(&album, next) else {
            return skipped(context, "no_source");
        };
        let after_ends_ms = entry_end_ms(self.tracks.entries.get(index));
        if let Some(playing) = self.playing.as_mut() {
            playing
                .player
                .queue_next(context, AudioSource::Stream(url), metadata);
            context.log(
                LogLevel::Info,
                format!("pharos: gapless queued track={id} after={}", playing.track),
            );
            playing.queued = Some(Queued {
                id,
                index: next,
                after_ends_ms,
            });
        }
    }

    /// The queued track took over from the one that ended: the server hears
    /// that one stopped and this one started, and the one after is queued.
    /// The tracks are the ones recorded when it was queued, not whatever
    /// album is open now.
    fn advanced(&mut self, context: &mut Context) {
        let Some(playing) = self.playing.as_mut() else {
            return;
        };
        let ended = playing.track.clone();
        let Some(queued) = playing.queued.take() else {
            context.log(
                LogLevel::Warn,
                format!("pharos: gapless hand-over with nothing queued track={ended}"),
            );
            return;
        };
        let body = api::report_body(&ended, queued.after_ends_ms, false);
        playing.track = queued.id;
        playing.index = queued.index;
        playing.ended = false;
        context.log(
            LogLevel::Info,
            format!(
                "pharos: track ended track={ended} verdict=gapless next={}",
                playing.track
            ),
        );
        self.post(
            context,
            Report::Stopped.url(self.server()),
            body,
            Work::Report(Report::Stopped),
        );
        self.report(context, Report::Started);
        self.queue_following(context);
    }

    /// Starts the track at `index` of `album`, whose tracks are loaded.
    fn play_track(&mut self, context: &mut Context, album: &Entry, index: usize, at: Option<u64>) {
        let Some((url, name, metadata, _)) = self.track_source(album, index) else {
            return;
        };
        let Some(entry) = self.tracks.entries.get(index) else {
            return;
        };
        let mut player = AudioPlayer::stream(url, &name)
            .metadata(metadata)
            .owns_back(true);
        if let Some(ms) = at {
            player = player.resuming_at(std::time::Duration::from_millis(ms));
        }
        player.set_cover(self.cover_of(&album.id));
        let track = entry.id.clone();
        let album = album.clone();
        self.stop_playing(context);
        player.start(context);
        player.play(context);
        context.log(
            LogLevel::Info,
            format!("pharos: play track={track} from_ms={}", at.unwrap_or(0)),
        );
        self.playing = Some(Playing {
            player,
            album,
            track,
            index,
            sound_reported: false,
            ended: false,
            queued: None,
        });
        self.report(context, Report::Started);
        self.report_timer = self.sleep(context, REPORT_SECONDS, Work::ReportTimer);
        self.queue_following(context);
    }

    fn stop_playing(&mut self, context: &mut Context) {
        if self.playing.is_some() {
            self.report(context, Report::Stopped);
        }
        if let Some(playing) = self.playing.as_mut() {
            playing.player.pause(context);
        }
        self.playing = None;
        if let Some(timer) = self.report_timer.take() {
            context.cancel(timer);
        }
    }

    /// Tells pharos where the listener is. A report that fails is logged and
    /// not retried: the next one carries a newer place anyway.
    fn report(&mut self, context: &mut Context, report: Report) {
        let Some(playing) = self.playing.as_mut() else {
            return;
        };
        let position_ms = u64::try_from(playing.player.position().as_millis()).unwrap_or(u64::MAX);
        let paused = !playing.player.is_playing();
        playing.sound_reported = !paused;
        let body = api::report_body(&playing.track, position_ms, paused);
        self.post(
            context,
            report.url(self.server()),
            body,
            Work::Report(report),
        );
    }

    fn completed(&mut self, context: &mut Context, work: Work, bytes: &[u8]) {
        match work {
            Work::Initiate => match api::parse_initiate(bytes) {
                Some((code, secret)) => {
                    self.view = View::SignIn { code: Some(code) };
                    self.sleep(context, POLL_SECONDS, Work::Wait { secret });
                }
                None => self.problem("Pharos sent back no sign-in code."),
            },
            Work::Wait { secret } => {
                if matches!(self.view, View::SignIn { .. }) {
                    let url = api::connect_url(self.server(), &secret);
                    self.fetch(context, url, Work::Poll { secret });
                }
            }
            Work::Poll { secret } => {
                if api::parse_connected(bytes) {
                    let body = api::finish_body(&secret);
                    self.post(context, api::finish_url(self.server()), body, Work::Finish);
                } else {
                    self.sleep(context, POLL_SECONDS, Work::Wait { secret });
                }
            }
            Work::Finish => match api::parse_account(bytes) {
                Some(account) => {
                    context.log(LogLevel::Info, "pharos: signed in");
                    context.store().save(ACCOUNT_KEY, account.encode());
                    self.account = Some(account);
                    self.load_views(context);
                }
                None => self.problem("Pharos approved the code but sent no sign-in."),
            },
            Work::Views => match api::parse_views(bytes) {
                Some(sections) => self.sections = Some(sections),
                None => self.problem("Pharos sent a list of libraries this app could not read."),
            },
            Work::Listening => self.listening_arrived(context, bytes),
            Work::ListeningAlbum { id } => {
                self.album_described(context, &id, api::parse_item(bytes));
            }
            Work::Cover { id } => self.cover_arrived(context, &id, bytes),
            Work::Shelf { kind, start } => self.shelf_arrived(context, kind, start, bytes),
            Work::Tracks { album, start } => {
                // A reply for an album the reader has since left is stale.
                if self.album.as_ref().is_none_or(|open| open.id != album)
                    || start != self.tracks.entries.len()
                {
                    return;
                }
                match api::parse_page(bytes) {
                    Some(page) => {
                        let got = page.entries.len();
                        self.tracks.total = page.total;
                        self.tracks.entries.extend(page.entries);
                        // An album is small: fetch the rest straight away.
                        let loaded = self.tracks.entries.len();
                        let more = got > 0 && loaded < self.tracks.total;
                        // The track after the playing one may have just
                        // arrived (a track started on the last loaded row).
                        if self.playing.as_ref().is_some_and(|p| p.album.id == album) {
                            self.queue_following(context);
                        }
                        if more {
                            self.load_tracks(context, album, loaded);
                        }
                        self.carry_on(context, more);
                    }
                    None => self.problem("Pharos sent a list this app could not read."),
                }
            }
            Work::Report(report) => {
                context.log(
                    LogLevel::Info,
                    format!("pharos: report {} sent", report.label()),
                );
            }
            Work::DrawWait => {}
            Work::CoverRetry { seconds } => self.covers.advance(seconds),
            Work::ReportTimer => {
                if self
                    .playing
                    .as_ref()
                    .is_some_and(|playing| playing.player.is_playing())
                {
                    self.report(context, Report::Progress);
                }
                if self.playing.is_some() {
                    self.report_timer = self.sleep(context, REPORT_SECONDS, Work::ReportTimer);
                }
            }
        }
    }

    /// Plays the track the album was opened to carry on from, once it has
    /// loaded and the listener has asked to; forgets it when the album turns
    /// out not to hold it.
    fn carry_on(&mut self, context: &mut Context, more: bool) {
        let Some((track, at)) = self.resume_at.clone() else {
            return;
        };
        match self
            .tracks
            .entries
            .iter()
            .position(|entry| entry.id == track)
        {
            Some(index) if self.resume_now => {
                self.resume_at = None;
                self.resume_now = false;
                self.play_from(context, index, Some(at));
            }
            None if !more => {
                context.log(
                    LogLevel::Info,
                    format!("pharos: resume track={track} not in its album"),
                );
                self.resume_at = None;
            }
            Some(_) | None => {}
        }
    }

    /// Takes one block of a shelf and asks for the next until the listing is
    /// read.
    fn shelf_arrived(&mut self, context: &mut Context, kind: Kind, start: usize, bytes: &[u8]) {
        // A reply for a shelf the reader has since left is stale.
        if !matches!(self.view, View::Library(open) if open == kind)
            || self.kind != kind
            || start != self.shelf.sent()
        {
            return;
        }
        let Some(page) = api::parse_page(bytes) else {
            if start == 0 {
                self.log_search(
                    context,
                    kind,
                    0,
                    search::Outcome::Failed,
                    "unreadable reply",
                );
            }
            return self.problem("Pharos sent a list this app could not read.");
        };
        if start == 0 {
            let outcome = if page.total == 0 {
                search::Outcome::Empty
            } else {
                search::Outcome::Found
            };
            self.log_search(context, kind, page.total, outcome, "pharos answered");
        }
        let kept = page.entries.into_iter().filter(|entry| kind.keeps(entry));
        self.shelf
            .take_block(start, page.sent, page.total, kept, MAX_SHELF);
        self.more_shelf(context);
    }

    /// The line of a search of the shelf, when the shelf is a search's.
    fn log_search(
        &self,
        context: &mut Context,
        kind: Kind,
        results: usize,
        outcome: search::Outcome,
        reason: &str,
    ) {
        if let Some(term) = &self.search {
            context.log(
                LogLevel::Info,
                search::log_line(
                    &kind.label().to_ascii_lowercase(),
                    term,
                    results,
                    outcome,
                    reason,
                ),
            );
        }
    }

    fn failed(&mut self, context: &mut Context, work: Work, error: TaskError) {
        context.log(
            LogLevel::Info,
            format!("pharos: {} failed: {error:?}", work_label(&work)),
        );
        match (work, error) {
            // A cover that fails keeps its glyph and nothing else changes.
            (Work::Cover { id }, error) => self.cover_errored(context, &id, error),
            (_, TaskError::Unauthorized) if self.account.is_some() => {
                // Signed out on the server (the device removed, or the
                // password changed): forget the token and sign in again.
                self.sign_out(context);
            }
            // The libraries failing while Change server is asked leave the
            // question showing (review finding 5082269691): Keep it asks for
            // them again, as nothing was kept.
            (Work::Views, _) if matches!(self.view, View::ConfirmServer) => {}
            // A lost report only costs the server a moment of the listener's
            // place, and the home screen does without its Continue listening
            // row until it is shown again.
            (
                Work::Report(_)
                | Work::ReportTimer
                | Work::DrawWait
                | Work::CoverRetry { .. }
                | Work::Listening,
                _,
            ) => {}
            // The album keeps the name its track gave it, and the glyph.
            (Work::ListeningAlbum { id }, _) => self.album_described(context, &id, None),
            // The shelf keeps what loaded, and the rest is read when it is
            // opened again.
            (Work::Shelf { start, .. }, _) if start > 0 => self.shelf.finish(),
            // A search made offline looks through what is loaded here.
            (Work::Shelf { .. }, TaskError::Offline) if self.search.is_some() => {
                self.search_here(context, TaskError::Offline);
            }
            (Work::Shelf { kind, .. }, error) if self.search.is_some() => {
                let reason = format!("task error {error:?}");
                self.log_search(context, kind, 0, search::Outcome::Failed, &reason);
                self.problem(format!("Pharos could not search ({error:?})."));
            }
            // A later block of tracks fails in the background, maybe while the
            // listener is in the player: keep what loaded, and opening the
            // album again fetches the rest.
            (Work::Tracks { start, .. }, _) if start > 0 => {}
            // A code nobody approved expires; ask for a fresh one.
            (Work::Poll { .. }, TaskError::NotFound) => self.sign_in(context),
            (_, TaskError::Offline) => {
                self.problem("The reader is offline. Turn on Wi-Fi and try again.");
            }
            (_, error) => self.problem(format!("Pharos could not be reached ({error:?}).")),
        }
    }

    fn problem(&mut self, why: impl Into<String>) {
        self.view = View::Problem(why.into());
    }

    /// The second line of a track row: who, and how long.
    fn summary(entry: &Entry) -> String {
        let mut summary = entry.by.clone();
        if let Some(ms) = entry.runtime_ms {
            if !summary.is_empty() {
                summary.push_str(" · ");
            }
            summary.push_str(&api::clock(ms));
        }
        summary
    }

    /// The track rows at `indices`, numbered from one.
    fn rows(page: &Page, indices: &[usize]) -> Vec<(String, String, String, u16)> {
        indices
            .iter()
            .filter_map(|&index| {
                let entry = page.entries.get(index)?;
                Some((
                    format!("row-{index}"),
                    entry.name.clone(),
                    Self::summary(entry),
                    u16::try_from(index + 1).unwrap_or(u16::MAX),
                ))
            })
            .collect()
    }

    /// The top of an album's first page: the cover beside the title, the
    /// artist, the year and the length.
    fn masthead(&self, album: &Entry) -> ScreenBuilder {
        let mut facts = Vec::new();
        if let Some(year) = album.year {
            facts.push(("Year", year.to_string()));
        }
        if let Some(ms) = album.runtime_ms {
            facts.push(("Length", api::clock(ms)));
        }
        let by = (!album.by.is_empty()).then(|| album.by.clone());
        let teaser = about::teaser(&album.overview, about::TEASER_CHARS);
        let mut screen =
            self.now_playing(ScreenBuilder::new("pharos-album").top_bar(self.kind.label()));
        if matches!(teaser, Some((_, true))) {
            screen = screen.top_bar_action("about", "About");
        }
        let screen = screen.hero(
            self.cover_of(&album.id),
            HERO_COVER_MM,
            album.name.clone(),
            by,
            facts,
        );
        let screen = match teaser {
            Some((shown, _)) => screen.text(shown),
            None => screen,
        };
        // Opened from Continue listening: the way to carry on, on the page,
        // as well as the hold on the home tile.
        match &self.resume_at {
            Some((track, at)) => {
                let number = self
                    .tracks
                    .entries
                    .iter()
                    .position(|entry| entry.id == *track)
                    .map(|index| format!("track {} ", index + 1))
                    .unwrap_or_default();
                screen.primary_button("resume", format!("Resume {number}at {}", api::clock(*at)))
            }
            None => screen,
        }
    }

    /// The tracks split into pages. The first page sits under the masthead,
    /// so it holds fewer rows than the rest; its room is measured, not guessed.
    fn track_pages(&self, context: &Context, album: &Entry) -> Vec<Vec<usize>> {
        let summaries: Vec<String> = self.tracks.entries.iter().map(Self::summary).collect();
        let sectioned: Vec<(Option<&str>, &str, &str)> = self
            .tracks
            .entries
            .iter()
            .zip(&summaries)
            .map(|(entry, summary)| (None, entry.name.as_str(), summary.as_str()))
            .collect();
        let placed = self.masthead(album).build();
        let under = context.paginate_rows_in_sections_under(
            &sectioned,
            false,
            Position::AtTheFoot,
            &placed,
        );
        let first = under.into_iter().next().unwrap_or_default();
        let taken = first.len();
        let rest: Vec<(&str, &str)> = sectioned
            .iter()
            .skip(taken)
            .map(|&(_, name, summary)| (name, summary))
            .collect();
        let mut pages = vec![first];
        for page in context.paginate_rows(&rest, false) {
            if !page.is_empty() {
                pages.push(page.into_iter().map(|index| index + taken).collect());
            }
        }
        pages
    }

    fn screen(&self, context: &Context) -> Screen {
        match &self.view {
            View::Opening => ScreenBuilder::new("pharos").top_bar("Pharos").build(),
            View::Address { problem } => self.address_screen(*problem),
            View::ConfirmServer => ScreenBuilder::new("pharos-change-server")
                .top_bar("Pharos")
                .confirm(
                    "Change server",
                    "This signs out and removes the books downloaded to this reader.",
                    ("server-change", "Change server"),
                    ("server-keep", "Keep it"),
                )
                .build(),
            View::ChangingServer => ScreenBuilder::new("pharos-changing-server")
                .top_bar("Pharos")
                .activity("Changing server", None)
                .build(),
            View::SignIn { code: None } => ScreenBuilder::new("pharos-sign-in")
                .top_bar("Sign in to Pharos")
                .activity("Asking Pharos for a sign-in code", None)
                .button(EDIT_SERVER, "Change server")
                .build(),
            View::SignIn { code: Some(code) } => ScreenBuilder::new("pharos-sign-in")
                .top_bar("Sign in to Pharos")
                .heading(code.clone())
                .text(
                    "On a phone or computer signed in to Pharos, open Quick Connect \
                     and enter this code.",
                )
                .button(EDIT_SERVER, "Change server")
                .build(),
            View::Home => self.home_screen(context),
            View::Library(kind) => self.library_screen(context, *kind),
            View::Books => self.reading.screen(context, &|id| self.cover_of(id)),
            View::Album(album) if self.about.is_some() => self
                .now_playing(about::screen(
                    context,
                    "pharos-album-about",
                    &album.name,
                    &album.overview,
                    self.about.unwrap_or_default(),
                    ("page-back", "page-next"),
                ))
                .build()
                .with_own_back(true),
            View::Album(album) if self.tracks.entries.is_empty() => self
                .masthead(album)
                .activity("Loading the tracks", None)
                .build()
                .with_own_back(true),
            View::Album(album) => {
                let pages = self.track_pages(context, album);
                let page = self.page.min(pages.len().saturating_sub(1));
                let indices = pages.get(page).map_or(&[][..], Vec::as_slice);
                // Only the first page has room for the masthead.
                let screen = if page == 0 {
                    self.masthead(album)
                } else {
                    self.now_playing(ScreenBuilder::new("pharos-album").top_bar(album.name.clone()))
                };
                screen
                    .rows(Self::rows(&self.tracks, indices))
                    .page_turns("page-back", "page-next")
                    .build()
                    .with_own_back(true)
            }
            View::Player => match &self.playing {
                Some(playing) => playing.player.screen_for(context),
                None => ScreenBuilder::new("pharos")
                    .error_state("Nothing is playing.")
                    .build(),
            },
            // Before signing in, the address may be what is wrong: offer to
            // change it.
            View::Problem(why) if self.account.is_none() => ScreenBuilder::new("pharos-problem")
                .top_bar("Pharos")
                .error_state(why.clone())
                .primary_button("retry", "Try again")
                .button(EDIT_SERVER, "Change server")
                .build(),
            View::Problem(why) => ScreenBuilder::new("pharos-problem")
                .top_bar("Pharos")
                .error_state(why.clone())
                .primary_button("retry", "Try again")
                .build(),
        }
    }

    /// Asks for the server's address: the build's own when it has one, or
    /// the reader's keyboard for a typed one. The field opens when tapped,
    /// not with the screen, so the choice stays in reach behind it.
    fn address_screen(&self, problem: Option<&'static str>) -> Screen {
        let screen = ScreenBuilder::new("pharos-address")
            .top_bar("Pharos")
            .owns_back(self.entry.is_open());
        if self.entry.is_open() {
            return screen
                .text_entry_with_hint(
                    &self.entry,
                    "Your Pharos server address",
                    problem.unwrap_or("It starts with https://"),
                    "Connect",
                )
                .build();
        }
        let screen = screen.heading("Your Pharos server address");
        let screen = match problem {
            Some(problem) => screen.banner(BannerLevel::Attention, problem),
            None => screen,
        };
        let options: Vec<(&str, String)> = BUILD_SERVER
            .map(|build| (USE_BUILD_SERVER, format!("Use {build}")))
            .into_iter()
            .collect();
        screen
            .choose("", options)
            .or_type(TYPE_SERVER, "Type the address...")
            .build()
    }

    /// The tiles of the shelf page showing, each with its cover when it has
    /// arrived and its glyph until then.
    fn tiles(&self, context: &Context) -> Vec<(String, String, Glyph, Option<TilePicture>)> {
        self.shelf.page_tiles(context, |index, entry| {
            (
                format!("tile-{index}"),
                entry.name.clone(),
                Self::glyph(self.kind),
                self.cover_of(&entry.id),
            )
        })
    }

    /// Answers the letter picker on the shelf. Whether the action was its.
    fn pick_letter(&mut self, context: &Context, action: ActionId) -> bool {
        matches!(self.view, View::Library(_)) && self.shelf.pick_letter(context, action)
    }

    fn glyph(kind: Kind) -> Glyph {
        match kind {
            Kind::Music => Glyph::Music,
            Kind::Audiobooks => Glyph::Headphones,
            Kind::Books => Glyph::Books,
        }
    }

    /// The tiles of the home screen's Continue listening row.
    #[allow(clippy::type_complexity)]
    fn listening_tiles(
        &self,
        count: usize,
    ) -> Vec<(
        String,
        String,
        String,
        Glyph,
        String,
        Option<TilePicture>,
        TileState,
    )> {
        self.listening
            .iter()
            .take(count)
            .enumerate()
            .map(|(index, resumed)| {
                let glyph = if resumed.album.audiobook {
                    Glyph::Headphones
                } else {
                    Glyph::Music
                };
                (
                    format!("listen-{index}"),
                    resumed.album.name.clone(),
                    resumed.album.by.clone(),
                    glyph,
                    format!("listen-hold-{index}"),
                    self.cover_of(&format!("{HOME_COVER}{}", resumed.album.id)),
                    TileState::Normal,
                )
            })
            .collect()
    }

    /// The tiles of the Continue reading row, with each book's id.
    #[allow(clippy::type_complexity)]
    fn reading_tiles(
        &self,
        count: usize,
    ) -> Vec<(
        String,
        String,
        String,
        Glyph,
        String,
        Option<TilePicture>,
        TileState,
    )> {
        self.reading
            .recent()
            .into_iter()
            .take(count)
            .enumerate()
            .map(|(index, book)| {
                (
                    format!("read-{index}"),
                    book.title.clone(),
                    book.author.clone(),
                    Glyph::Book,
                    format!("read-hold-{index}"),
                    self.cover_of(&format!("{HOME_COVER}{}", book.id)),
                    TileState::Normal,
                )
            })
            .collect()
    }

    /// How many tiles each recent row shows: one row's worth, and a row left
    /// out, reading first, when the screen would not fit the panel with it.
    /// The layout engine is the judge, as it is of every other screen.
    fn home_rows(&self, context: &Context) -> (usize, usize) {
        let columns = Self::home_columns(context);
        let listening = self.listening.len().min(columns);
        let reading = self.reading.recent().len().min(columns);
        let metrics = context.metrics();
        [(listening, reading), (listening, 0), (0, reading)]
            .into_iter()
            .find(|&(listening, reading)| {
                self.home_with(listening, reading)
                    .validate(&metrics)
                    .is_empty()
            })
            .unwrap_or((0, 0))
    }

    /// The top of the home screen: its bar and the recent rows that have
    /// something in them.
    fn recent_rows(&self, listening: usize, reading: usize) -> ScreenBuilder {
        let mut screen = self
            .now_playing(ScreenBuilder::new("pharos-home").top_bar("Pharos"))
            .top_bar_overflow(
                HOME_MENU,
                self.home_menu_open,
                [("change-server", "Change server"), ("sign-out", "Sign out")],
            );
        if listening > 0 {
            screen = screen
                .section("Continue listening")
                .contextual_picture_tiles(TileShape::Square, self.listening_tiles(listening));
        }
        if reading > 0 {
            screen = screen
                .section("Continue reading")
                .contextual_picture_tiles(TileShape::Square, self.reading_tiles(reading));
        }
        if listening + reading > 0 {
            screen = screen.section("Libraries");
        }
        screen
    }

    /// The covers on the home screen, as `(id, cover tag)`.
    fn home_covers(&self, context: &Context) -> Vec<(String, Option<String>)> {
        let (listening, reading) = self.home_rows(context);
        self.listening
            .iter()
            .take(listening)
            .map(|resumed| (resumed.album.id.clone(), resumed.album.image_tag.clone()))
            .chain(
                self.reading
                    .recent()
                    .into_iter()
                    .take(reading)
                    .map(|book| (book.id, book.image_tag)),
            )
            .map(|(id, tag)| (format!("{HOME_COVER}{id}"), tag))
            .collect()
    }

    /// What was last listened to and read, then one tile for each kind of
    /// library the owner can see (V1445).
    fn home_screen(&self, context: &Context) -> Screen {
        let (listening, reading) = self.home_rows(context);
        self.home_with(listening, reading)
    }

    /// The home screen with this many tiles in each recent row.
    fn home_with(&self, listening: usize, reading: usize) -> Screen {
        let screen = self.recent_rows(listening, reading);
        let screen = match &self.sections {
            None => screen.activity("Loading your libraries", None),
            Some(sections) if sections.is_empty() => {
                screen.text("Pharos shows no music, audiobooks or books for this account.")
            }
            Some(sections) => screen.tiles(sections.iter().map(|section| {
                (
                    format!("section-{}", section.kind.label().to_lowercase()),
                    section.kind.label(),
                    Self::glyph(section.kind),
                )
            })),
        };
        screen.build()
    }

    /// Answers input on the address and confirm screens. Whether it was one.
    fn address_action(&mut self, context: &mut Context, action: ActionId) -> bool {
        match self.view {
            View::Address { .. } => {
                if self.entry.is_open() && action == ActionId::BACK {
                    self.ask_server(context, None);
                } else if let Some(typing) = self.entry.handle(action) {
                    match typing {
                        Typing::Submitted(text) => self.typed_server(context, &text),
                        Typing::Cancelled => self.view = View::Address { problem: None },
                        _ => {}
                    }
                    self.show(context);
                } else if action == action_id(USE_BUILD_SERVER) {
                    // Kept as the choice, as a typed one is, so a restart
                    // does not go back to an address saved before (review
                    // finding 5079671834).
                    if let Some(build) = BUILD_SERVER.and_then(|b| api::server_address(b).ok()) {
                        self.commit_server(context, build);
                    }
                    self.show(context);
                } else {
                    // Back on the address screen has nowhere to go, and is
                    // answered with the screen already showing.
                    self.show(context);
                }
                true
            }
            View::Home if action == action_id("sign-out") => {
                self.sign_out(context);
                self.show(context);
                true
            }
            View::Home if action == action_id("change-server") => {
                self.view = View::ConfirmServer;
                self.show(context);
                true
            }
            View::ConfirmServer => {
                if action == action_id("server-change") {
                    self.change_server(context);
                } else if self.account.is_some() {
                    let asking = self.tasks.iter().any(|(_, w)| matches!(w, Work::Views));
                    if self.sections.is_none() && !asking {
                        self.load_views(context);
                    } else {
                        self.go_home(context);
                    }
                    self.show(context);
                } else {
                    // Kept before a sign-in: sign in to it again.
                    self.cancel_server_work(context);
                    self.sign_in(context);
                    self.show(context);
                }
                true
            }
            // Nothing to do but wait for the store.
            View::ChangingServer => {
                self.show(context);
                true
            }
            _ => false,
        }
    }

    /// Opens or closes the home screen's menu. Any input while it is open
    /// closes it, and only Sign out and Change server go on to be answered: a tap outside it
    /// arrives as Back, which must not leave home. Whether the input was used.
    fn home_menu(&mut self, action: ActionId) -> bool {
        if !matches!(self.view, View::Home) {
            return false;
        }
        if action == action_id(HOME_MENU) {
            self.home_menu_open = !self.home_menu_open;
            return true;
        }
        std::mem::take(&mut self.home_menu_open)
            && action != action_id("sign-out")
            && action != action_id("change-server")
    }

    /// Answers a tap on the home screen: a recent tile, or a section.
    fn home_action(&mut self, context: &mut Context, action: ActionId) {
        if self.open_recent(context, action) {
            return;
        }
        let kinds = [Kind::Music, Kind::Audiobooks, Kind::Books];
        if let Some(kind) = kinds
            .into_iter()
            .find(|kind| action == action_id(&format!("section-{}", kind.label().to_lowercase())))
        {
            self.open_section(context, kind);
        }
    }

    /// Answers a recent tile, as every Pharos home screen does: a tap opens
    /// the album's or the book's page, which offers Resume or Read, and a
    /// hold carries on at once. Whether the action was one.
    fn open_recent(&mut self, context: &mut Context, action: ActionId) -> bool {
        let (listening, reading) = self.home_rows(context);
        let tapped = Self::indexed(action, "listen", listening).map(|index| (index, false));
        let held = Self::indexed(action, "listen-hold", listening).map(|index| (index, true));
        if let Some((index, now)) = tapped.or(held) {
            if let Some(resumed) = self.listening.get(index).cloned() {
                self.kind = if resumed.album.audiobook {
                    Kind::Audiobooks
                } else {
                    Kind::Music
                };
                self.shelf.set_shape(Self::shape(self.kind));
                context.log(
                    LogLevel::Info,
                    format!(
                        "pharos: home open album={} track={} at_ms={} play_now={now}",
                        resumed.album.id, resumed.track, resumed.position_ms
                    ),
                );
                self.open_album(context, resumed.album);
                self.resume_at = Some((resumed.track, resumed.position_ms));
                self.resume_now = now;
                self.album_from_home = true;
            }
            return true;
        }
        let tapped = Self::indexed(action, "read", reading).map(|index| (index, false));
        let held = Self::indexed(action, "read-hold", reading).map(|index| (index, true));
        if let Some((index, now)) = tapped.or(held) {
            let book = self.reading.recent().into_iter().nth(index);
            if let (Some(book), Some(account)) = (book, self.account.clone()) {
                context.log(
                    LogLevel::Info,
                    format!("pharos: home open book={} read_now={now}", book.id),
                );
                let opened = if now {
                    self.reading.continue_book(context, &account, &book.id)
                } else {
                    self.reading.show_book(context, &account, &book.id)
                };
                if opened {
                    self.view = View::Books;
                }
            }
            return true;
        }
        false
    }

    /// Adds the way back to the player while something plays: Back from the
    /// player keeps the track going, and choosing it again would restart it.
    /// A shelf: its search field, a shelf with nothing yet, or its grid.
    fn library_screen(&self, context: &Context, kind: Kind) -> Screen {
        if self.search_entry.is_open() {
            return ScreenBuilder::new("pharos-search")
                .top_bar(format!("Search {}", kind.label()))
                .text_entry(&self.search_entry, "Title or artist", "Search")
                .build()
                .with_own_back(true);
        }
        if self.shelf.entries.is_empty() {
            let screen =
                self.now_playing(ScreenBuilder::new("pharos-library").top_bar(kind.label()));
            let screen = self.search_banner(screen);
            let noun = kind.noun();
            let screen = match (&self.search, self.shelf.is_done()) {
                (Some(term), true) => screen
                    .text(format!("No {noun} match \u{201c}{term}\u{201d}."))
                    .button("search", "Search again"),
                (None, true) => screen.text(format!("No {noun} here yet.")),
                (Some(_), false) => screen.activity(format!("Searching your {noun}"), None),
                (None, false) => screen.activity(format!("Loading your {noun}"), None),
            };
            return screen.build().with_own_back(true);
        }
        let title = match &self.search {
            Some(term) => search::title(term, self.shelf.counted(), kind.noun()),
            None => format!(
                "{} · {} {}",
                kind.label(),
                self.shelf.counted(),
                kind.noun()
            ),
        };
        let screen = self
            .now_playing(ScreenBuilder::new("pharos-library").top_bar(title))
            .top_bar_action("search", "Search")
            .top_bar_action("letters", "A–Z");
        self.search_banner(screen)
            .picture_tiles(self.shelf.shape(), self.tiles(context))
            .page_turns("page-back", "page-next")
            .compose(|screen| self.shelf.letter_picker(context, screen))
            .build()
            .with_own_back(true)
    }

    /// The offline notice over a search's results made from what is here.
    fn search_banner(&self, screen: ScreenBuilder) -> ScreenBuilder {
        if self.search_offline {
            screen.banner(kobo_sdk::BannerLevel::Attention, search::OFFLINE)
        } else {
            screen
        }
    }

    fn now_playing(&self, screen: ScreenBuilder) -> ScreenBuilder {
        if self.playing.is_some() {
            screen.top_bar_action("now-playing", "Playing")
        } else {
            screen
        }
    }

    fn show(&mut self, context: &mut Context) {
        self.end_draw_wait(context);
        self.more_shelf(context);
        self.shelf.catch_up();
        let screen = self.screen(context);
        self.shown = Some(screen.clone());
        context.set_screen(screen);
    }

    /// [`Self::show`], unless the screen is the one already showing. The
    /// runtime re-renders and re-compares the whole panel for every screen it
    /// is sent, so a cover arriving for a page not on show, or a report
    /// answered, would cost a full redraw for nothing. Only for task answers:
    /// a screen after input is always sent, because the runtime waits on one
    /// after handing Back over.
    /// Whether a screen was sent.
    fn show_if_changed(&mut self, context: &mut Context) -> bool {
        self.end_draw_wait(context);
        self.more_shelf(context);
        let screen = self.screen(context);
        if self.shown.as_ref() == Some(&screen) {
            return false;
        }
        let screen = if self.shelf.is_caught_up() {
            screen
        } else {
            self.shelf.catch_up();
            self.screen(context)
        };
        self.shown = Some(screen.clone());
        context.set_screen(screen);
        true
    }

    /// Starts the wait for what the screen shows, unless one is running.
    /// Without a task slot to spare it draws now rather than wait unbounded.
    fn begin_draw_wait(&mut self, context: &mut Context) -> bool {
        if self.draw_wait.is_some() {
            return true;
        }
        self.draw_wait = self.sleep(context, DRAW_WAIT_SECONDS, Work::DrawWait);
        self.draw_wait.is_some()
    }

    fn end_draw_wait(&mut self, context: &mut Context) {
        if let Some(task) = self.draw_wait.take() {
            context.cancel(task);
            self.tasks.retain(|(held, _)| *held != task);
        }
    }

    /// Draws what input asked for. A page opened or turned to waits for its
    /// albums and covers and is drawn once with them, not once bare and again
    /// as they land (B1458). Back is always answered at once: the runtime
    /// waits on a screen for it.
    fn answer_input(&mut self, context: &mut Context, action: ActionId) {
        if action != ActionId::BACK && self.screen_loading(context) {
            if self.begin_draw_wait(context) {
                self.log_draw(context, "held", "input");
                return;
            }
            // No task slot for the wait: drawing now beats waiting unbounded.
            self.log_draw(context, "drawn-no-slot", "input");
        } else {
            self.log_draw(context, "drawn", "input");
        }
        self.show(context);
    }

    /// Records a draw decision for the frame log: what was decided, what
    /// prompted it, and what the screen still waited on (B1458).
    fn log_draw(&self, context: &mut Context, verdict: &str, cause: &str) {
        let view = match &self.view {
            View::Opening => "opening",
            View::Address { .. } => "address",
            View::ConfirmServer => "confirm-server",
            View::ChangingServer => "changing-server",
            View::SignIn { .. } => "sign-in",
            View::Home => "home",
            View::Library(_) => "shelf",
            View::Books => "books",
            View::Album(_) => "album",
            View::Player => "player",
            View::Problem(_) => "problem",
        };
        let message = format!(
            "pharos: draw {verdict} view={view} cause={cause} page={} in_flight={} covers_pending={} waiting={}",
            self.shelf.page_number(),
            context.tasks_in_flight(),
            self.page_covers_pending(context),
            self.draw_wait.is_some(),
        );
        context.log(LogLevel::Info, message);
    }

    /// Which of `visible` things an action named `{prefix}-{index}` chose.
    fn indexed(action: ActionId, prefix: &str, visible: usize) -> Option<usize> {
        (0..visible).find(|index| action == action_id(&format!("{prefix}-{index}")))
    }

    fn turn(&mut self, context: &Context, forward: bool) {
        if matches!(self.view, View::Library(_)) {
            self.shelf.turn(context, forward);
            return;
        }
        let pages = match &self.view {
            View::Album(album) if self.about.is_some() => {
                about::page_count(context, &album.overview)
            }
            View::Album(album) => self.track_pages(context, album).len().max(1),
            _ => return,
        };
        let current = match (&self.view, self.about.as_mut()) {
            (_, Some(about)) => about,
            _ => &mut self.page,
        };
        if forward && *current + 1 < pages {
            *current += 1;
        } else if !forward && *current > 0 {
            *current -= 1;
        }
    }
}

fn work_label(work: &Work) -> &'static str {
    match work {
        Work::Initiate => "initiate",
        Work::Wait { .. } => "wait",
        Work::Poll { .. } => "poll",
        Work::Finish => "finish",
        Work::Views => "views",
        Work::Listening => "listening",
        Work::ListeningAlbum { .. } => "listening-album",
        Work::Shelf { .. } => "shelf",
        Work::Cover { .. } => "cover",
        Work::Tracks { .. } => "tracks",
        Work::Report(report) => report.label(),
        Work::ReportTimer => "report-timer",
        Work::DrawWait => "draw-wait",
        Work::CoverRetry { .. } => "cover-retry",
    }
}

impl KoboApp for Pharos {
    fn on_start(&mut self, context: &mut Context) {
        if self.server_known {
            context.store().load(ACCOUNT_KEY);
        } else {
            context.store().load(SERVER_KEY);
        }
        self.show(context);
    }

    fn on_store(&mut self, context: &mut Context, result: StoreResult) {
        if let StoreResult::Loaded { key, value } = result {
            if key == SERVER_KEY {
                self.server_read(context, value.as_deref());
                return;
            }
            if key != ACCOUNT_KEY {
                return;
            }
            match value.as_deref().and_then(Account::decode) {
                Some(account) => {
                    self.account = Some(account);
                    self.load_views(context);
                    // An empty home drawn now would cost a panel update of
                    // its own before the filled-in one.
                    if self.home_loading(context) && self.begin_draw_wait(context) {
                        return;
                    }
                }
                None => self.sign_in(context),
            }
            self.show(context);
        }
    }

    fn on_load(&mut self, context: &mut Context, key: &str, result: StoreResult) {
        if self.reading.sync_loaded(context, key, &result) {
            // A sync that took marks into the open book changes its page.
            if matches!(self.view, View::Books) {
                self.show_if_changed(context);
            }
            return;
        }
        if key == books::KEY {
            self.reading.loaded(&result);
            if let Some(Change::Index { server }) = self.changing.clone() {
                self.index_read_for(context, server);
                return;
            }
            // Places kept while offline are told again at start-up.
            self.reading.flush(context);
            self.reading.fetch_known(context);
            self.refresh_covers(context);
            if matches!(self.view, View::Home) {
                if !self.home_loading(context) {
                    self.show_if_changed(context);
                }
                return;
            }
            self.show(context);
        } else {
            self.on_store(context, result);
        }
    }

    fn on_save(&mut self, context: &mut Context, key: &str, result: StoreResult) {
        if Reading::sync_saved(context, key, &result) {
            return;
        }
        if self.change_saved(context, key, &result) {
            return;
        }
        if key == books::KEY {
            self.reading.saved(context, &result);
            if self.index_emptied(context, &result) {
                return;
            }
            self.show(context);
        } else {
            self.on_store(context, result);
        }
    }

    fn on_shelf(&mut self, context: &mut Context, name: &str, result: StoreResult) {
        if self.reading.shelf(context, name, &result) {
            self.show(context);
        }
    }

    fn on_action(&mut self, context: &mut Context, action: ActionId) {
        // Input is always answered with a draw, and the wait's task slot is
        // wanted for what the input asks for.
        self.end_draw_wait(context);
        if self.address_action(context, action) {
            return;
        }
        if matches!(self.view, View::Books) {
            match self.reading.action(context, action) {
                Leave::Back => self.go_home(context),
                Leave::SignOut => self.sign_out(context),
                Leave::Stay => {}
            }
            self.refresh_covers(context);
            self.show(context);
            return;
        }
        if matches!(self.view, View::Player) {
            if action == ActionId::BACK {
                // Backing out keeps the track playing, as the player says.
                self.view = self
                    .album
                    .clone()
                    .map_or(View::Library(self.kind), View::Album);
                self.show(context);
                return;
            }
            if let Some(playing) = self.playing.as_mut() {
                let was_playing = playing.player.is_playing();
                if playing.player.press(context, action) {
                    if playing.player.is_playing() != was_playing {
                        self.report(context, Report::Progress);
                    }
                    self.show(context);
                    return;
                }
            }
        }
        if self.search_typed(context, action) {
            return;
        }
        if self.home_menu(action) || self.pick_letter(context, action) {
            self.refresh_covers(context);
            self.show(context);
            return;
        }
        if action == ActionId::BACK {
            self.back(context);
        } else if action == action_id(EDIT_SERVER)
            && self.account.is_none()
            && matches!(self.view, View::Problem(_) | View::SignIn { .. })
        {
            self.edit_server(context);
        } else if action == action_id("retry") {
            match self.account {
                Some(_) => self.load_views(context),
                None => self.sign_in(context),
            }
        } else if action == action_id("resume") && matches!(self.view, View::Album(_)) {
            self.resume_now = true;
            let more = self.tracks.total == 0 || self.tracks.entries.len() < self.tracks.total;
            self.carry_on(context, more);
        } else if action == action_id("about") && matches!(self.view, View::Album(_)) {
            self.about = Some(0);
        } else if action == action_id("now-playing") && self.playing.is_some() {
            self.view = View::Player;
        } else if action == action_id("page-next") {
            self.turn(context, true);
        } else if action == action_id("page-back") {
            self.turn(context, false);
        } else {
            let visible = match &self.view {
                View::Library(_) => self.shelf.entries.len(),
                View::Album(_) => self.tracks.entries.len(),
                _ => 0,
            };
            if matches!(self.view, View::Home) {
                self.home_action(context, action);
            }
            match &self.view {
                View::Library(_) => {
                    if let Some(index) = Self::indexed(action, "tile", visible) {
                        if let Some(album) = self.shelf.entries.get(index).cloned() {
                            self.open_album(context, album);
                        }
                    }
                }
                View::Album(_) => {
                    if let Some(index) = Self::indexed(action, "row", visible) {
                        self.play(context, index);
                    }
                }
                _ => {}
            }
        }
        self.refresh_covers(context);
        self.answer_input(context, action);
    }

    fn on_device_result(
        &mut self,
        context: &mut Context,
        request: DeviceRequest,
        result: DeviceResult,
    ) {
        if let Some(playing) = self.playing.as_mut() {
            if playing.player.on_device_result(context, &request, &result) {
                // The first moment sound really runs is worth a report: the
                // started one went before the stream had loaded.
                if playing.player.is_playing() && !playing.sound_reported {
                    self.report(context, Report::Progress);
                }
                if self
                    .playing
                    .as_mut()
                    .is_some_and(|playing| playing.player.take_advanced())
                {
                    self.advanced(context);
                }
                if self
                    .playing
                    .as_ref()
                    .is_some_and(|playing| playing.player.is_finished())
                {
                    self.track_ended(context);
                }
                if matches!(self.view, View::Player) {
                    self.show(context);
                }
            }
        }
    }

    fn on_task(&mut self, context: &mut Context, task: TaskId, outcome: TaskOutcome) {
        // Pharos answered, so the reader is online: tell it the places kept
        // while it was not.
        if matches!(outcome, TaskOutcome::Completed(_)) {
            self.reading.flush(context);
        }
        if let Some(playing) = self.playing.as_mut() {
            if playing.player.on_task(context, task, &outcome) {
                if matches!(self.view, View::Player) {
                    self.show(context);
                }
                return;
            }
        }
        if let Some(leave) = self.reading.task(context, task, &outcome) {
            if leave == Leave::SignOut {
                self.sign_out(context);
            }
            self.refresh_covers(context);
            if matches!(self.view, View::Home) {
                if !self.home_loading(context) {
                    self.show_if_changed(context);
                }
                return;
            }
            // The book list opened from home is drawn once its blocks and the
            // covers of the page showing are in, while the wait for it runs.
            if matches!(self.view, View::Books)
                && self.draw_wait.is_some()
                && self.screen_loading(context)
            {
                self.log_draw(context, "held", "reading");
                return;
            }
            // Only a change to what is shown is drawn: a download's pieces
            // move the progress a megabyte at a time (B1472).
            let verdict = if self.show_if_changed(context) {
                "drawn"
            } else {
                "unchanged"
            };
            self.log_draw(context, verdict, "reading");
            return;
        }
        let Some(position) = self.tasks.iter().position(|(id, _)| *id == task) else {
            return;
        };
        let (_, work) = self.tasks.swap_remove(position);
        let cause = work_label(&work);
        let was_cover = matches!(work, Work::Cover { .. });
        let waited = matches!(work, Work::DrawWait);
        if waited {
            self.draw_wait = None;
        }
        if self.report_timer == Some(task) {
            self.report_timer = None;
        }
        if self.cover_retry == Some(task) {
            self.cover_retry = None;
            self.covers.sleep_ended();
        }
        match outcome {
            TaskOutcome::Completed(bytes) => self.completed(context, work, &bytes),
            TaskOutcome::Failed(error) => self.failed(context, work, error),
            TaskOutcome::Cancelled => {}
        }
        self.refresh_covers(context);
        // The runtime waits out each panel update before it reads the next
        // message, so a page whose covers were drawn as each arrived took one
        // panel update per cover. They are drawn together once all are in.
        if was_cover && self.page_covers_pending(context) {
            self.log_draw(context, "held", cause);
            return;
        }
        // The home screen is drawn once, when what it lists and the covers
        // it shows are all in, not once per answer on the way (B1457).
        if !waited && matches!(self.view, View::Home) && self.home_loading(context) {
            self.log_draw(context, "held", cause);
            return;
        }
        // A shelf page is drawn once its albums and covers are in, and the
        // book list opened from home once its blocks and covers are.
        let holding = match self.view {
            View::Library(_) => self.shelf_loading(context),
            View::Books => self.draw_wait.is_some() && self.screen_loading(context),
            _ => false,
        };
        if !waited && holding {
            self.log_draw(context, "held", cause);
            return;
        }
        let verdict = if self.show_if_changed(context) {
            "drawn"
        } else {
            "unchanged"
        };
        self.log_draw(context, verdict, cause);
    }
}

fn main() -> ExitCode {
    match kobo_sdk::run("pharos", Pharos::default()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("pharos: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests;
