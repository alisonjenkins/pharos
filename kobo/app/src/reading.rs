//! The Books screens: the list, a book's detail page, the download, and the
//! reader.
//!
//! A book is downloaded in pieces (`GET /Items/{id}/Download`, with the
//! account's header), checked, written to the app's shelf, and opened with
//! `kobo-bookview`. The shelf file is named after the book, so a downloaded
//! book is a record in the `books-v1` list and a file under that name. Where
//! the reader stopped is kept in the same record, as `calibre-web` does.

use crate::about;
use crate::api::{self, Account};
use crate::books::{self, Book, Kind, Piece, Saved, Shelf, Support};
use crate::filters::{self, Narrow, Order, ReadState};
use crate::place_sync::{self, Answer, Place};
use crate::search;
use crate::shelf;
use crate::sync::{self, Listed, Mark, Record, Tally, Trigger};
use crate::MAX_JSON;
use kobo_bookview::comic::Outcome as ComicOutcome;
use kobo_bookview::shelf_comic::{ComicStep, ShelfComic};
use kobo_bookview::{BookView, ShelfFault, ShelfStep, Step};
use kobo_read::{Memory, Outcome};
use kobo_sdk::keyboard::{TextEntry, Typing};
use kobo_sdk::{
    action_id, ActionId, BannerLevel, Context, Glyph, Header, LogLevel, Screen, ScreenBuilder,
    ShelfDownload, ShelfProgress, StoreResult, Task, TaskError, TaskId, TaskOutcome, TilePicture,
    TileShape, TileState,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Instant;

/// How wide the cover is on a book's detail page, in millimetres: the same as
/// an album's masthead, so the two detail pages look alike.
const DETAIL_COVER_MM: u16 = 26;
/// The most characters of a description on a book's detail page. Only a few
/// buttons sit beneath it, so it can run to about eight lines of the
/// smallest reader's text before the rest moves to its About pages.
const DETAIL_TEASER_CHARS: usize = 480;

/// Where the caller goes after the Books screens handled something.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Leave {
    Stay,
    /// Back to the shelf it was opened from.
    Back,
    /// The server no longer knows this sign-in.
    SignOut,
}

/// What [`Reading::forget_downloads`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Forgot {
    /// The index could not be read: nothing removed, the index kept.
    Unreadable,
    /// The books removed; the emptied index is the shelf write numbered so.
    Writing(u64),
    /// The books removed, but the emptied index cannot be written.
    Unwritable,
}

#[derive(Debug, Default, PartialEq)]
enum Load {
    #[default]
    Unloaded,
    Loading,
    Ready,
    /// The record could not be read. Nothing is written over it.
    Blocked,
}

/// The most bytes of an opening taken: pharos sends about 6000 characters.
const MAX_OPENING: u32 = 64 * 1024;

/// Shown on the detail page when pharos has no opening for the book.
const NO_OPENING: &str = "This book has no opening Pharos can show.";

/// What the screen is showing, when no book is open.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Mode {
    #[default]
    List,
    /// The menu of the book at this index in the list.
    Menu(usize),
    /// A page of the description of the book at this index.
    About { index: usize, page: usize },
    /// A page of the opening of the book at this index, held in
    /// [`Reading::opening`].
    Opening { index: usize, page: usize },
    /// The filter screen, changing [`Reading::draft`] (V1451).
    Filter,
    /// This page of the subjects to narrow to.
    Subjects(u16),
}

/// The opening text of the book whose detail page is open. Dropped when that
/// page is left.
#[derive(Default)]
enum Opening {
    #[default]
    None,
    Loading(TaskId),
    Ready(String),
}

/// The one piece of work that may be running.
#[derive(Default)]
enum Job {
    #[default]
    Idle,
    /// A piece is being fetched; `received` bytes are already on the shelf.
    Downloading {
        task: Option<TaskId>,
        received: usize,
    },
    /// A fetched piece is being written. The book is never held whole: each
    /// piece goes to the shelf before the next is asked for.
    Writing {
        /// What the shelf holds once this piece lands.
        received: usize,
        /// This piece finishes the file.
        last: bool,
    },
    Opening(ShelfDownload),
    /// An EPUB is being opened off the shelf a part at a time; the view
    /// asks for each part.
    OpeningShelf(Instant),
    Removing(String),
}

/// One request of a sync, sent one at a time.
#[derive(Clone, Debug)]
enum SyncStep {
    /// Add this mark on pharos.
    Add(Mark),
    /// Send this mark's note to annotation `id`.
    Note(u64, Mark),
    /// Delete annotation `id`, held under this key in the record with this
    /// note's fingerprint.
    Delete(u64, String, Option<u32>),
}

/// A sync of one book's marks with pharos (V1589), running beside reading.
struct SyncRun {
    book: String,
    user: String,
    trigger: Trigger,
    /// Whether the store has answered for the record of the last sync.
    record_in: bool,
    /// That record, when there is one for this account.
    record: Option<Record>,
    listed: Option<Listed>,
    list_task: Option<TaskId>,
    /// The list's pages read so far, and the count and revision the first
    /// one gave.
    entries: Vec<(u64, Option<Mark>)>,
    /// Each listed annotation's updated time, sent with a note written to
    /// it so the write lands only on what was listed.
    stamps: BTreeMap<u64, i64>,
    expected: Option<usize>,
    revision: Option<String>,
    pages: usize,
    steps: VecDeque<SyncStep>,
    in_flight: Option<(TaskId, SyncStep)>,
    /// What will be on both sides once the steps are done.
    after: Record,
    /// Keys a delete of failed for: kept in the record, so the copies still
    /// on pharos are deleted next time and never pulled back.
    held_back: BTreeSet<String>,
    /// The notes that did not land, by annotation id, mark key and note
    /// fingerprint: owed by that copy if another took the note.
    missed: Vec<(u64, String, u32)>,
    /// The shelf write that holds the marks this sync took here, when it
    /// took any: the record waits for it to land.
    awaits: Option<u64>,
    tally: Tally,
    /// Why a step failed, for the log line.
    trouble: Option<String>,
}

#[allow(clippy::struct_excessive_bools)] // independent flags, each documented
pub struct Reading {
    server: String,
    version: &'static str,
    account: Option<Account>,
    load: Load,
    shelf: Shelf,
    list: shelf::Shelf<Book>,
    list_task: Option<(TaskId, usize)>,
    list_failed: Option<String>,
    /// How the list is narrowed and ordered (V1451).
    narrow: Narrow,
    /// The narrowing being chosen on the filter screen, applied by its
    /// Show books button.
    draft: Narrow,
    /// The subjects pharos's books carry, once asked for.
    subjects: Option<Vec<String>>,
    subjects_task: Option<TaskId>,
    subjects_failed: bool,
    mode: Mode,
    notice: Option<(BannerLevel, String)>,
    /// The book being downloaded, opened or removed.
    current: Option<Book>,
    /// A book whose saved file was unreadable: the next open downloads again.
    damaged: Option<String>,
    job: Job,
    view: BookView,
    /// A book of page pictures, a PDF or a comic, read off the shelf a page at a time
    /// (V1461).
    comic: ShelfComic,
    opened: bool,
    /// The record being written, until the runtime answers.
    write: Option<Vec<u8>>,
    /// The record as the store last said it kept it (read, or a write
    /// landed): what a reader started again would find. `None` until read.
    kept: Option<Vec<u8>>,
    /// A change came while a write was out; write again when it lands.
    dirty: bool,
    /// Books on the reader that are not in the list loaded so far, asked
    /// for by id so the home screen can show them (V1445).
    known: Vec<Book>,
    known_task: Option<TaskId>,
    /// Whether the open book came from the home screen, which closing it
    /// returns to.
    from_home: bool,
    /// The book whose detail page the home screen opened, which need not be
    /// in the list loaded so far. While set, the detail and About pages
    /// show it rather than a book of the list.
    home_book: Option<Book>,
    opening: Opening,
    /// The field Search opens on the reader's keyboard (V1588).
    search_entry: TextEntry,
    /// Downloaded books as pharos last described them, so a search made
    /// offline has their titles and authors.
    here: Vec<Book>,
    /// The sync of a book's marks running, if one is (V1589).
    sync: Option<SyncRun>,
    /// Syncs asked for while another ran, one per book, in the order first
    /// asked: run one after another.
    sync_queue: VecDeque<(String, Trigger)>,
    /// How many writes of the book list record were sent, and the last one
    /// the store said it kept.
    writes: u64,
    landed: u64,
    /// Sync records waiting for the shelf write holding their marks: the
    /// book, that write, and the record.
    held_records: Vec<(String, u64, Vec<u8>)>,
    /// What the last sync of each book compared and agreed this session,
    /// whether or not the store holds it yet: the marks in memory are
    /// compared with this, not with an older record waiting to be replaced.
    baselines: BTreeMap<String, Record>,
    /// Books another account's marks were taken off, waiting for the shelf
    /// write that says so: the book and that write. Only then is the other
    /// account's sync record forgotten.
    handoffs: Vec<(String, u64)>,
    /// Books whose marks were another account's when this one opened them:
    /// their last record is not this memory's, so nothing is taken as
    /// deleted until a sync writes a new one.
    claimed: BTreeSet<String>,
    /// Books whose memory last passed [`books::MAX_MEMORY`], with its size:
    /// the shelf keeps the one before, which the reader no longer holds, so
    /// no sync compares either with the record until a memory fits again
    /// (V1589).
    unkept: BTreeMap<String, usize>,
    /// The device's wall clock in unix milliseconds, 0 when it has none.
    wall: fn() -> u64,
    /// The last place sent for the open book: its id, when, and where.
    last_sent: Option<(String, u64, String)>,
    /// Where the open book opened: its id and place. Not told until the
    /// reader moves from it.
    opened_place: Option<(String, String)>,
    /// The reader has been somewhere other than where the open book opened:
    /// until then a keep there is no reading to send, whatever a flush of
    /// an older place since made the last send (CR #1626).
    moved_since_open: bool,
    /// The open book's place when last kept: its id and place. A keep
    /// anywhere else is a move, and only a move is a newer reading.
    /// With when it was reached, which a send of it carries as `ReadAt`
    /// however much later it goes (CR #1626).
    kept_place: Option<(String, String, u64)>,
    /// Places on their way to Pharos, with the book each is for.
    reports: Vec<(TaskId, String, Place)>,
    /// The ask for the open book's place on Pharos.
    place_task: Option<(TaskId, String)>,
    /// Pharos's place, offered on the open book and not yet answered.
    offer: Option<(String, Answer)>,
}

/// Places sent at once when the ones kept are sent again.
const MAX_SENDING: usize = 4;

/// The device's clock in unix milliseconds; 0 when it has none to give.
fn system_millis() -> u64 {
    use kobo_sdk::clock::{Clock, SystemClock};
    SystemClock::reader().now().map_or(0, |now| now.unix_millis)
}

impl Reading {
    #[must_use]
    pub fn new(server: &str, version: &'static str) -> Self {
        Self {
            server: server.to_owned(),
            version,
            account: None,
            load: Load::Unloaded,
            shelf: Shelf::default(),
            list: shelf::Shelf::new(TileShape::Portrait),
            list_task: None,
            list_failed: None,
            narrow: Narrow::default(),
            draft: Narrow::default(),
            subjects: None,
            subjects_task: None,
            subjects_failed: false,
            mode: Mode::List,
            notice: None,
            current: None,
            damaged: None,
            job: Job::Idle,
            view: BookView::default(),
            comic: ShelfComic::new(),
            opened: false,
            write: None,
            kept: None,
            dirty: false,
            known: Vec::new(),
            known_task: None,
            from_home: false,
            home_book: None,
            opening: Opening::None,
            search_entry: TextEntry::new().opened_by("books-search"),
            here: Vec::new(),
            sync: None,
            sync_queue: VecDeque::new(),
            writes: 0,
            landed: 0,
            held_records: Vec::new(),
            baselines: BTreeMap::new(),
            handoffs: Vec::new(),
            claimed: BTreeSet::new(),
            unkept: BTreeMap::new(),
            wall: system_millis,
            last_sent: None,
            opened_place: None,
            moved_since_open: false,
            kept_place: None,
            reports: Vec::new(),
            place_task: None,
            offer: None,
        }
    }

    /// Takes `server` as the one the books come from.
    pub fn set_server(&mut self, server: &str) {
        server.clone_into(&mut self.server);
    }

    /// Removes every downloaded book and the record of them, as they belong
    /// to the server being left, and writes the emptied record: the change
    /// goes on once the store has kept it ([`Self::write_landed`]), so the
    /// index never lists the books of a server no longer in use.
    pub fn forget_downloads(&mut self, context: &mut Context) -> Forgot {
        // An index that could not be read lists no books, so their sync
        // records cannot be told apart: it is kept, with them, rather than
        // dropped and its records left to judge a fresh download (review
        // finding 5080808577). The reader still says it could not read it.
        if self.load != Load::Ready {
            context.log(
                LogLevel::Warn,
                format!(
                    "pharos: server change kept the download index load={:?}: its books' sync records cannot be told",
                    self.load
                ),
            );
            return Forgot::Unreadable;
        }
        let files: Vec<String> = self.shelf.saved.iter().map(|s| s.file.clone()).collect();
        let removed = files.len();
        for file in files {
            // Each book's sync record and queued sync go too, as a single
            // removal's do (review finding 5079671853).
            self.forget_sync_record(context, &file);
            context.shelf().remove(file);
        }
        self.shelf = Shelf::default();
        let written = self.save(context);
        context.log(
            LogLevel::Info,
            format!("pharos: server change removed downloads={removed} write={written:?}"),
        );
        written.map_or(Forgot::Unwritable, Forgot::Writing)
    }

    /// Whether the shelf write numbered `write` has been kept.
    #[must_use]
    pub fn write_landed(&self, write: u64) -> bool {
        self.landed >= write
    }

    /// Whether the download index has been read, or found unreadable.
    #[must_use]
    pub fn index_settled(&self) -> bool {
        matches!(self.load, Load::Ready | Load::Blocked)
    }

    /// Reads an index that could not be read again: the reader's storage
    /// may have recovered since. `true` when a read is on its way.
    pub fn reload_blocked_index(&mut self, context: &mut Context) -> bool {
        if self.load != Load::Blocked {
            return false;
        }
        self.load = Load::Loading;
        context.store().load(books::KEY);
        true
    }

    /// Reads the download index, if nothing has asked for it yet.
    pub fn load_index(&mut self, context: &mut Context) {
        if self.load == Load::Unloaded {
            self.load = Load::Loading;
            context.store().load(books::KEY);
        }
    }

    /// Forgets everything of the signed-in account.
    pub fn reset(&mut self, context: &mut Context) {
        match &self.job {
            Job::Downloading { task, .. } => {
                if let Some(task) = task {
                    context.cancel(*task);
                }
                self.abandon_download(context);
            }
            Job::Writing { .. } => self.abandon_download(context),
            _ => {}
        }
        self.view.close(context);
        self.comic.close(context);
        *self = Self::new(&self.server.clone(), self.version);
    }

    /// Shows the Books screens for `account`, loading what they need once.
    pub fn open(&mut self, context: &mut Context, account: &Account) {
        self.prepare(context, account);
        self.mode = Mode::List;
        self.notice = None;
        self.from_home = false;
        self.home_book = None;
        self.drop_opening(context);
        if self.list.entries.is_empty() {
            self.load_list(context, 0);
        }
    }

    /// Reads the record of downloaded books, if it has not been, so the home
    /// screen knows what was read here.
    pub fn prepare(&mut self, context: &mut Context, account: &Account) {
        self.account = Some(account.clone());
        if self.load == Load::Unloaded {
            self.load = Load::Loading;
            context.store().load(books::KEY);
        }
    }

    /// The book `id`, from the list or from those asked for by id.
    fn book(&self, id: &str) -> Option<&Book> {
        self.list
            .entries
            .iter()
            .chain(&self.known)
            .find(|book| book.id == id)
    }

    /// Whether the book list is showing and a block of it is on its way.
    /// A book's detail page opened from home does not wait on the list.
    #[must_use]
    pub fn list_loading(&self) -> bool {
        !self.opened && self.mode == Mode::List && self.list_task.is_some()
    }

    /// Whether the home screen's Continue reading row is still waiting on
    /// pharos describing the books read here. The record of them is local
    /// and is not waited for.
    #[must_use]
    pub fn recent_loading(&self) -> bool {
        self.known_task.is_some()
    }

    /// The books read on this reader, the most recently read first, as far
    /// as pharos has described them (V1445).
    #[must_use]
    pub fn recent(&self) -> Vec<Book> {
        self.shelf
            .recent()
            .filter_map(|saved| self.book(&saved.id).cloned())
            .collect()
    }

    /// Asks pharos about the books read here that it has not described yet.
    pub fn fetch_known(&mut self, context: &mut Context) {
        if self.known_task.is_some() {
            return;
        }
        let Some(account) = &self.account else {
            return;
        };
        let missing: Vec<&str> = self
            .shelf
            .recent()
            .map(|saved| saved.id.as_str())
            .filter(|id| self.book(id).is_none())
            .collect();
        if missing.is_empty() {
            return;
        }
        self.known_task = context.spawn(Task::Fetch {
            url: books::by_ids_url(&self.server, account, &missing),
            offset: 0,
            max_bytes: MAX_JSON,
            credential: None,
            headers: self.headers(),
        });
    }

    /// Opens the book `id`, read here before, from the home screen: where
    /// the reader stopped, and closing it goes back home. `false` when it
    /// is not one of [`Self::recent`].
    pub fn continue_book(&mut self, context: &mut Context, account: &Account, id: &str) -> bool {
        let Some(book) = self.recent().into_iter().find(|book| book.id == id) else {
            return false;
        };
        self.open(context, account);
        self.from_home = true;
        self.begin_book(context, book);
        true
    }

    /// Opens the detail page of the book `id`, read here before, from the
    /// home screen; Back from it, or closing the book read from it, goes
    /// back home. `false` when it is not one of [`Self::recent`].
    pub fn show_book(&mut self, context: &mut Context, account: &Account, id: &str) -> bool {
        let Some(book) = self.recent().into_iter().find(|book| book.id == id) else {
            return false;
        };
        self.open(context, account);
        self.from_home = true;
        self.home_book = Some(book);
        self.mode = Mode::Menu(0);
        true
    }

    /// The book a detail or About page at `index` shows.
    fn detail_book(&self, index: usize) -> Option<&Book> {
        self.home_book
            .as_ref()
            .or_else(|| self.list.entries.get(index))
    }

    fn headers(&self) -> Vec<Header> {
        let token = self.account.as_ref().map(|account| account.token.as_str());
        vec![Header::new(
            "X-Emby-Authorization",
            api::client_header_value(self.version, token),
        )]
    }

    fn load_list(&mut self, context: &mut Context, start: usize) {
        let Some(account) = &self.account else {
            return;
        };
        if self.list_task.is_some() {
            return;
        }
        self.list_failed = None;
        let downloaded: Vec<&str> = self
            .shelf
            .saved
            .iter()
            .map(|saved| saved.id.as_str())
            .collect();
        if self.narrow.downloaded && downloaded.is_empty() {
            // Nothing is on this reader, so there is nothing to ask for.
            self.list.restart();
            return;
        }
        let task = context.spawn(Task::Fetch {
            url: books::list_url(&self.server, account, start, &self.narrow, &downloaded),
            offset: 0,
            max_bytes: MAX_JSON,
            credential: None,
            headers: self.headers(),
        });
        match task {
            Some(task) => self.list_task = Some((task, start)),
            None => self.list_failed = Some("The book list could not be requested.".to_owned()),
        }
    }

    fn say(&mut self, level: BannerLevel, text: impl Into<String>) {
        self.notice = Some((level, text.into()));
    }

    fn busy(&self) -> bool {
        !matches!(self.job, Job::Idle)
    }

    fn downloaded(&self, book: &Book) -> bool {
        self.shelf.get(&book.id).is_some()
    }

    /// Whether the list is the screen, so its covers are wanted and waited
    /// for: not while a book is open or being fetched, nor under a menu.
    fn list_showing(&self) -> bool {
        !(self.opened || self.mode != Mode::List || self.busy())
    }

    /// The covers worth having now, as `(book id, cover tag)`: an open
    /// detail page's first, then the list page showing and the next one, so
    /// turning, or going back to the list, finds them ready.
    #[must_use]
    pub fn wanted_covers(&self, context: &Context) -> Vec<(String, String)> {
        if self.opened || self.busy() {
            return Vec::new();
        }
        let detail = match self.mode {
            Mode::List => None,
            // The list may change under these, so nothing is fetched for it.
            Mode::Filter | Mode::Subjects(_) => return Vec::new(),
            Mode::Menu(index) | Mode::About { index, .. } | Mode::Opening { index, .. } => {
                self.detail_book(index)
            }
        };
        let listed = self
            .list
            .wanted(context)
            .into_iter()
            .filter(|book| detail.is_none_or(|detail| detail.id != book.id));
        detail
            .into_iter()
            .chain(listed)
            .filter_map(shelf::Shelf::tagged)
            .collect()
    }

    /// Whether a cover on the page showing is still to come, `unready` saying
    /// of a cover's id that it is asked for and not here yet, or not asked
    /// for yet.
    #[must_use]
    pub fn covers_pending(&self, context: &Context, unready: &dyn Fn(&str) -> bool) -> bool {
        self.list_showing() && self.list.covers_pending(context, unready)
    }

    /// Whether the screen showing still waits on the list: a block of it is
    /// on its way, or a cover on the page showing is still to come.
    #[must_use]
    pub fn loading(&self, context: &Context, unready: &dyn Fn(&str) -> bool) -> bool {
        self.list.loading(context, self.list_loading(), &|id| {
            self.list_showing() && unready(id)
        })
    }

    /// How many covers one page holds.
    #[must_use]
    pub fn per_page(&self, context: &Context) -> usize {
        self.list.per_page(context)
    }

    /// The tiles of the page showing. A book this reader cannot open says
    /// so under its title, in place of its author, and stays tappable so a
    /// tap can say why; a downloaded one carries the held mark and its menu.
    #[allow(clippy::type_complexity)]
    fn tiles(
        &self,
        context: &Context,
        cover: &dyn Fn(&str) -> Option<TilePicture>,
    ) -> Vec<(
        String,
        String,
        String,
        Glyph,
        String,
        Option<TilePicture>,
        TileState,
    )> {
        self.list.page_tiles(context, |index, book| {
            let subtitle = match book.support {
                Support::Cannot(_) => "Can't open here".to_owned(),
                Support::Reads(_) => book.author.clone(),
            };
            let (menu, state) = if self.downloaded(book) {
                (format!("book-menu-{index}"), TileState::Held)
            } else {
                (String::new(), TileState::Normal)
            };
            (
                format!("book-{index}"),
                book.title.clone(),
                subtitle,
                Glyph::Book,
                menu,
                cover(&book.id),
                state,
            )
        })
    }

    /// Answers the letter picker on the list. Whether the action was its.
    fn pick_letter(&mut self, context: &Context, action: ActionId) -> bool {
        self.mode == Mode::List && self.list.pick_letter(context, action)
    }

    fn banner(&self, screen: ScreenBuilder) -> ScreenBuilder {
        match &self.notice {
            Some((level, text)) => screen.banner(*level, text),
            None => screen,
        }
    }

    fn busy_screen(&self) -> Option<Screen> {
        match &self.job {
            Job::Downloading { received, .. } | Job::Writing { received, .. } => {
                let received = u64::try_from(*received).unwrap_or(u64::MAX);
                let received = received - received % books::PROGRESS_STEP;
                return Some(own(self
                    .banner(ScreenBuilder::new("pharos-book-busy").top_bar("Downloading"))
                    .transfer("Downloading the book", received, None)
                    .button("books-cancel", "Cancel")));
            }
            Job::Opening(_) | Job::OpeningShelf(_) => {
                return Some(own(ScreenBuilder::new("pharos-book-busy")
                    .top_bar("Opening")
                    .activity("Opening the book", None)));
            }
            Job::Removing(_) => {
                return Some(own(ScreenBuilder::new("pharos-book-busy")
                    .top_bar("Removing")
                    .activity("Removing the download", None)));
            }
            Job::Idle => {}
        }
        None
    }

    #[must_use]
    pub fn screen(&self, context: &Context, cover: &dyn Fn(&str) -> Option<TilePicture>) -> Screen {
        if self.opened {
            let title = self
                .current
                .as_ref()
                .map_or("Book", |book| book.title.as_str());
            if let Some(screen) = self.comic.screen() {
                return screen.with_own_back(true);
            }
            if let Some((_, answer)) = &self.offer {
                return place_prompt(title, answer);
            }
            if let Some(screen) = self.view.screen(title) {
                // Back closes the book onto the list; left to the platform it
                // would leave Pharos for the launcher.
                return screen.with_own_back(true);
            }
        }
        if let Some(screen) = self.busy_screen() {
            return screen;
        }
        if let Mode::Menu(index) = self.mode {
            if let Some(book) = self.detail_book(index) {
                return own(self.detail(book, cover(&book.id)));
            }
        }
        if let Mode::About { index, page } = self.mode {
            if let Some(book) = self.detail_book(index) {
                return own(about::screen(
                    context,
                    "pharos-book-about",
                    &book.title,
                    &book.overview,
                    page,
                    ("book-about-back", "book-about-next"),
                ));
            }
        }
        if let Mode::Opening { index, page } = self.mode {
            if self.detail_book(index).is_some() {
                let text = match &self.opening {
                    Opening::Ready(text) => text.as_str(),
                    Opening::Loading(_) | Opening::None => "Loading the opening…",
                };
                return own(about::screen(
                    context,
                    "pharos-book-opening",
                    "Opening",
                    text,
                    page,
                    ("book-opening-back", "book-opening-next"),
                ));
            }
        }
        if self.mode == Mode::List && self.search_entry.is_open() {
            return own(self.search_screen());
        }
        if self.mode == Mode::Filter {
            return own(self.filter_screen());
        }
        if let Mode::Subjects(page) = self.mode {
            return own(self.subjects_screen(page));
        }
        if let Some(why) = &self.list_failed {
            return own(ScreenBuilder::new("pharos-books")
                .top_bar("Books")
                .error_state(why.clone())
                .primary_button("books-retry", "Try again"));
        }
        if self.list.entries.is_empty() {
            return own(self.empty_screen());
        }
        let title = match self.narrow.summary() {
            Some(summary) => format!("{summary} · {}", self.list.total),
            None => format!("Books · {}", self.list.total),
        };
        let mut screen = ScreenBuilder::new("pharos-books").top_bar(title);
        // The letters follow name order; in a date order they would jump
        // about, so they are offered only by name.
        if self.narrow.order == Order::Name {
            screen = screen.top_bar_action("letters", "A–Z");
        }
        let mut screen = self.banner(
            screen
                .top_bar_action("books-search", "Search")
                .top_bar_action("books-filter", "Filter"),
        );
        if self.load == Load::Blocked {
            screen = screen
                .banner(
                    BannerLevel::Error,
                    "Your downloaded books could not be read. They are kept.",
                )
                .banner_action("books-reload", "Try again");
        }
        own(screen
            .contextual_picture_tiles(TileShape::Portrait, self.tiles(context, cover))
            .page_turns("books-page-back", "books-page-next")
            .compose(|screen| self.list.letter_picker(context, screen)))
    }

    /// The search field, on the reader's keyboard.
    fn search_screen(&self) -> ScreenBuilder {
        ScreenBuilder::new("pharos-books-search")
            .top_bar("Search Books")
            .text_entry(&self.search_entry, "Title or author", "Search")
    }

    /// The list with no books in it: loading, or why there are none.
    fn empty_screen(&self) -> ScreenBuilder {
        let screen = self.banner(
            ScreenBuilder::new("pharos-books")
                .top_bar("Books")
                .top_bar_action("books-search", "Search")
                .top_bar_action("books-filter", "Filter"),
        );
        if self.list_task.is_some() {
            screen.activity("Loading your books", None)
        } else if self.narrow.search.is_some() {
            screen
                .text("No books match this search.")
                .button("books-search", "Search again")
        } else if self.narrow.narrows() {
            screen
                .text("No books match these filters.")
                .button("books-filter-reset", "Clear filters")
        } else {
            screen.text("Pharos has no books for this account.")
        }
    }

    /// The filter screen: the order, the read state, the subject and
    /// Downloaded only, as chosen so far (V1451).
    fn filter_screen(&self) -> ScreenBuilder {
        let draft = &self.draft;
        let order = Order::ALL
            .iter()
            .position(|o| *o == draft.order)
            .unwrap_or(0);
        let read = ReadState::ALL
            .iter()
            .position(|r| *r == draft.read)
            .unwrap_or(0);
        let subject = draft.subject.clone().unwrap_or_else(|| "All".to_owned());
        ScreenBuilder::new("pharos-book-filter")
            .top_bar("Filter books")
            .section("Sort by")
            .segmented(order, Order::ALL.map(|o| (o.action(), o.label())))
            .section("Read")
            .segmented(read, ReadState::ALL.map(|r| (r.action(), r.label())))
            .section_with_value("Subject", subject)
            .section_link("books-subjects", "Choose")
            .toggle(
                "books-downloaded",
                "Downloaded only",
                "Books downloaded to this device",
                draft.downloaded,
            )
            .primary_button("books-filter-apply", "Show books")
            .button("books-filter-clear", "Clear filters")
    }

    /// The subjects to narrow to, a page at a time, All first.
    fn subjects_screen(&self, page: u16) -> ScreenBuilder {
        let screen = ScreenBuilder::new("pharos-book-subjects").top_bar("Subject");
        let Some(subjects) = &self.subjects else {
            return if self.subjects_failed {
                screen
                    .error_state("The subjects could not be loaded.")
                    .primary_button("books-subjects-retry", "Try again")
            } else {
                screen.activity("Loading the subjects", None)
            };
        };
        let chosen = self
            .draft
            .subject
            .as_ref()
            .and_then(|subject| subjects.iter().position(|s| s == subject))
            .map_or(0, |index| index + 1);
        let options = std::iter::once((
            "books-subject-0".to_owned(),
            "All subjects".to_owned(),
            String::new(),
        ))
        .chain(subjects.iter().enumerate().map(|(index, name)| {
            (
                format!("books-subject-{}", index + 1),
                name.clone(),
                String::new(),
            )
        }));
        screen
            .option_list(
                "Show books on",
                page,
                "books-subjects-back",
                "books-subjects-next",
                options,
            )
            .chosen(chosen)
    }

    /// Asks pharos for the subjects, once, unless they are here or on
    /// their way.
    fn fetch_subjects(&mut self, context: &mut Context) {
        if self.subjects.is_some() || self.subjects_task.is_some() {
            return;
        }
        let Some(account) = &self.account else {
            return;
        };
        self.subjects_failed = false;
        self.subjects_task = context.spawn(Task::Fetch {
            url: filters::subjects_url(&self.server, &account.user_id),
            offset: 0,
            max_bytes: MAX_JSON,
            credential: None,
            headers: self.headers(),
        });
        if self.subjects_task.is_none() {
            self.subjects_failed = true;
        }
    }

    /// Answers the search field, and Back from a search's results, which is
    /// the list it was made from. Whether the action was theirs.
    fn search_action(&mut self, context: &mut Context, action: ActionId) -> bool {
        if self.mode != Mode::List {
            return false;
        }
        if let Some(typing) = self.search_entry.handle(action) {
            if let Typing::Submitted(typed) = typing {
                self.search_for(context, search::clean(&typed));
            }
            return true;
        }
        if action == ActionId::BACK && self.narrow.search.is_some() {
            self.search_for(context, None);
            return true;
        }
        false
    }

    /// Lists the books whose title or author holds every word of `term`,
    /// with the filters as they are; `None` lists them all again (V1588).
    fn search_for(&mut self, context: &mut Context, term: Option<String>) {
        self.notice = None;
        self.list.stop_picking();
        self.draft = self.narrow.clone();
        self.draft.search = term;
        self.apply_narrow(context);
    }

    /// Lists the books as [`Self::draft`] says, from the first, if that
    /// changes anything.
    fn apply_narrow(&mut self, context: &mut Context) {
        self.mode = Mode::List;
        if self.draft == self.narrow {
            return;
        }
        self.narrow = self.draft.clone();
        if let Some((task, _)) = self.list_task.take() {
            context.cancel(task);
        }
        self.list.clear();
        self.load_list(context, 0);
    }

    /// Answers the filter and subject screens. Whether the action was
    /// theirs.
    fn filter_action(&mut self, context: &mut Context, action: ActionId) -> bool {
        if action == action_id("books-filter") && self.mode == Mode::List {
            self.list.stop_picking();
            self.draft = self.narrow.clone();
            self.mode = Mode::Filter;
            self.fetch_subjects(context);
            return true;
        }
        if action == action_id("books-filter-reset") && self.mode == Mode::List {
            self.draft = Narrow::default();
            self.apply_narrow(context);
            return true;
        }
        match self.mode {
            Mode::Filter => {
                if action == ActionId::BACK {
                    self.mode = Mode::List;
                } else if action == action_id("books-filter-apply") {
                    self.apply_narrow(context);
                } else if action == action_id("books-filter-clear") {
                    self.draft = Narrow::default();
                } else if action == action_id("books-downloaded") {
                    self.draft.downloaded = !self.draft.downloaded;
                } else if action == action_id("books-subjects") {
                    // A failed ask waits for its Try again on that screen.
                    if !self.subjects_failed {
                        self.fetch_subjects(context);
                    }
                    self.mode = Mode::Subjects(self.subject_page(context));
                } else if let Some(order) = Order::ALL
                    .into_iter()
                    .find(|o| action == action_id(o.action()))
                {
                    self.draft.order = order;
                } else if let Some(read) = ReadState::ALL
                    .into_iter()
                    .find(|r| action == action_id(r.action()))
                {
                    self.draft.read = read;
                } else {
                    return false;
                }
                true
            }
            Mode::Subjects(page) => {
                if action == ActionId::BACK {
                    self.mode = Mode::Filter;
                } else if action == action_id("books-subjects-retry") {
                    self.fetch_subjects(context);
                } else if action == action_id("books-subjects-next") {
                    let last = self.subject_pages(context).saturating_sub(1);
                    self.mode = Mode::Subjects(page.saturating_add(1).min(last));
                } else if action == action_id("books-subjects-back") {
                    self.mode = Mode::Subjects(page.saturating_sub(1));
                } else if let Some(row) = self.subject_row(action) {
                    self.draft.subject = row
                        .checked_sub(1)
                        .and_then(|index| self.subjects.as_ref()?.get(index).cloned());
                    self.mode = Mode::Filter;
                } else {
                    return false;
                }
                true
            }
            _ => false,
        }
    }

    /// Which row of the subjects screen a tap names: 0 is All, then each
    /// subject in order.
    fn subject_row(&self, action: ActionId) -> Option<usize> {
        let count = self.subjects.as_ref()?.len();
        (0..=count).find(|row| action == action_id(&format!("books-subject-{row}")))
    }

    /// How many pages the subjects take, All among them.
    fn subject_pages(&self, context: &Context) -> u16 {
        let count = self.subjects.as_ref().map_or(0, Vec::len) + 1;
        u16::try_from(kobo_sdk::options_pages(count, &context.metrics(), false)).unwrap_or(u16::MAX)
    }

    /// The page holding the subject chosen so far.
    fn subject_page(&self, context: &Context) -> u16 {
        let Some(subjects) = &self.subjects else {
            return 0;
        };
        let index = self
            .draft
            .subject
            .as_ref()
            .and_then(|subject| subjects.iter().position(|s| s == subject))
            .map_or(0, |index| index + 1);
        let per_page = kobo_sdk::options_per_page(&context.metrics(), false).max(1);
        u16::try_from(index / per_page).unwrap_or(0)
    }

    /// A book's detail page: its cover beside the title and author, the
    /// start of its description, and what can be done with it.
    fn detail(&self, book: &Book, cover: Option<TilePicture>) -> ScreenBuilder {
        let by = (!book.author.is_empty()).then(|| book.author.clone());
        let downloaded = self.downloaded(book);
        let facts = if downloaded {
            vec![("On this device", "Downloaded".to_owned())]
        } else {
            Vec::new()
        };
        let mut screen = self
            .banner(ScreenBuilder::new("pharos-book-detail").top_bar("Books"))
            .hero(cover, DETAIL_COVER_MM, book.title.clone(), by, facts);
        let teaser = about::teaser(&book.overview, DETAIL_TEASER_CHARS);
        if let Some((shown, _)) = &teaser {
            screen = screen.text(shown.clone());
        }
        screen = match book.support {
            Support::Cannot(why) => screen.text(why),
            Support::Reads(_) if downloaded => screen
                .primary_button("book-read", "Read")
                .button("book-remove", "Remove download"),
            Support::Reads(_) => screen.primary_button("book-read", "Download"),
        };
        if matches!(teaser, Some((_, true))) {
            screen = screen.button("book-about", "About this book");
        }
        // Pharos reads an opening out of an EPUB's text; a PDF or a comic
        // has none it can give.
        if matches!(book.support, Support::Reads(kind) if kind != Kind::Pages) {
            screen = screen.button("book-opening", "Read the opening");
        }
        screen
    }

    /// The answer to loading the book list record.
    pub fn loaded(&mut self, result: &StoreResult) {
        let StoreResult::Loaded { value, .. } = result else {
            self.load = Load::Blocked;
            self.say(
                BannerLevel::Error,
                "Your downloaded books could not be read.",
            );
            return;
        };
        match value.as_deref() {
            None => {
                self.shelf = Shelf::default();
                self.kept = Some(self.shelf.encode());
                self.load = Load::Ready;
            }
            Some(bytes) => {
                if let Some(decoded) = Shelf::decode(bytes) {
                    self.kept = Some(decoded.encode());
                    self.shelf = decoded;
                    self.load = Load::Ready;
                } else {
                    self.load = Load::Blocked;
                    self.say(
                        BannerLevel::Error,
                        "Your downloaded books could not be read. They are kept.",
                    );
                }
            }
        }
    }

    /// The answer to saving the book list record.
    pub fn saved(&mut self, context: &mut Context, result: &StoreResult) {
        let sent = self.write.take();
        if matches!(result, StoreResult::Saved { .. }) {
            self.kept = sent;
            self.landed = self.writes;
            self.release_records(context, true);
            if std::mem::take(&mut self.dirty) {
                let _ = self.save(context);
            }
        } else {
            self.dirty = false;
            // No later write is sent, so no record waiting can be kept.
            self.release_records(context, false);
            self.say(
                BannerLevel::Error,
                "Your place in your books was not saved. Free some space on the reader.",
            );
        }
    }

    /// Writes the book list record. The number of the write that will hold
    /// the shelf as it is now; `None` when it is not written.
    fn save(&mut self, context: &mut Context) -> Option<u64> {
        if self.load != Load::Ready {
            return None;
        }
        if !self.shelf.fits() {
            // The places to send share the record with the shelf: they go
            // first, oldest first, so they never keep the books' memories
            // from being written (CR #1626).
            let mut dropped = 0usize;
            while !self.shelf.fits() && self.shelf.places.drop_oldest() {
                dropped += 1;
            }
            let fits = self.shelf.fits();
            context.log(
                LogLevel::Warn,
                format!(
                    "pharos: book list record over its limit dropped={dropped} \
                     outcome={} reason=places to send and notes go before the books",
                    if fits { "written" } else { "not_written" }
                ),
            );
            if !fits {
                self.say(
                    BannerLevel::Error,
                    "Your place in your books was not saved. Free some space on the reader.",
                );
                return None;
            }
        }
        if self.write.is_some() {
            self.dirty = true;
            return Some(self.writes + 1);
        }
        let bytes = self.shelf.encode();
        context.store().save(books::KEY, bytes.clone());
        self.write = Some(bytes);
        self.writes += 1;
        Some(self.writes)
    }

    /// The shelf write that will keep the shelf as it is now, when the
    /// store does not hold it so: the one out, or a new one. `Ok(None)` when
    /// the store holds it already; `Err` when it cannot be written.
    fn write_holding_now(&mut self, context: &mut Context) -> Result<Option<u64>, ()> {
        let now = self.shelf.encode();
        // Only with no write out: one out may hold a shelf other than this,
        // and once it lands the store holds that one until the next lands.
        if self.write.is_none() && self.kept.as_deref() == Some(now.as_slice()) {
            return Ok(None);
        }
        if !self.dirty && self.write.as_deref() == Some(now.as_slice()) {
            return Ok(Some(self.writes));
        }
        self.save(context).map(Some).ok_or(())
    }

    /// Sync records waiting on shelf writes: kept once the write holding
    /// their marks has landed; dropped when it failed, so the last record
    /// kept, which says less, is what the next sync compares with (V1589).
    fn release_records(&mut self, context: &mut Context, landed: bool) {
        let upto = self.landed;
        // Ahead of the records below, so a forget never takes away the
        // record that replaces the one it is for. A failed write leaves the
        // handoff waiting: a later write holds it too.
        let (handed, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.handoffs)
            .into_iter()
            .partition(|(_, write)| landed && *write <= upto);
        self.handoffs = waiting;
        for (book, write) in handed {
            if let Some(key) = sync::record_key(&book) {
                context.store().forget(key);
            }
            context.log(
                LogLevel::Info,
                format!(
                    "pharos: annotation sync record book={book} outcome=forgotten \
                     reason=shelf write {write} handing its memory to this account landed"
                ),
            );
        }
        let (ready, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.held_records)
            .into_iter()
            .partition(|(_, write, _)| !landed || *write <= upto);
        self.held_records = waiting;
        for (book, write, record) in ready {
            if landed {
                if let Some(key) = sync::record_key(&book) {
                    context.store().save(key, record);
                }
                context.log(
                    LogLevel::Info,
                    format!(
                        "pharos: annotation sync record book={book} outcome=kept \
                         reason=shelf write {write} holding its marks landed"
                    ),
                );
            } else {
                context.log(
                    LogLevel::Warn,
                    format!(
                        "pharos: annotation sync record book={book} outcome=dropped \
                         reason=shelf write {write} holding its marks failed"
                    ),
                );
            }
        }
    }

    /// What a shelf answer did to the open page book: `None` when it was
    /// not for it, else whether the screen wants drawing.
    fn comic_step(&mut self, context: &mut Context, step: ComicStep) -> Option<bool> {
        match step {
            ComicStep::Elsewhere => None,
            ComicStep::Busy => Some(false),
            ComicStep::Changed => {
                // A turn or jump that waited for its page moves the place
                // only when the page is in: keep it then.
                let moved = match (&self.current, self.comic.memory()) {
                    (Some(book), Some(memory)) => self
                        .shelf
                        .get(&book.id)
                        .is_some_and(|saved| saved.memory.as_bytes() != memory.as_slice()),
                    _ => false,
                };
                if moved {
                    self.keep_place(context);
                }
                Some(true)
            }
            ComicStep::Opened => {
                if let Job::OpeningShelf(started) = std::mem::take(&mut self.job) {
                    step_taken(context, "open", started, 0);
                }
                self.opened = true;
                self.notice = None;
                Some(true)
            }
            ComicStep::Failed(why) => {
                if let Job::OpeningShelf(started) = std::mem::take(&mut self.job) {
                    step_taken(context, "open", started, 0);
                }
                if let Some(book) = &self.current {
                    context.log(
                        LogLevel::Info,
                        format!(
                            "pharos: book open refused id={} from=shelf kind=pages why={why}",
                            book.id
                        ),
                    );
                }
                self.damaged_copy(
                    "The downloaded book is incomplete or unreadable. Open it again to download it.",
                    true,
                );
                Some(true)
            }
        }
    }

    /// The answer to a shelf request. `true` if a transfer here wanted it.
    pub fn shelf(&mut self, context: &mut Context, name: &str, result: &StoreResult) -> bool {
        let step = self.comic.shelf(context, name, result);
        if let Some(wanted) = self.comic_step(context, step) {
            return wanted;
        }
        match self.view.shelf(context, name, result) {
            ShelfStep::Elsewhere => {}
            ShelfStep::Busy => return false,
            ShelfStep::Opened => {
                if let Job::OpeningShelf(started) = std::mem::take(&mut self.job) {
                    step_taken(context, "open", started, 0);
                }
                self.opened_prose(context);
                return true;
            }
            ShelfStep::Failed(fault) => {
                if let Job::OpeningShelf(started) = std::mem::take(&mut self.job) {
                    step_taken(context, "open", started, 0);
                }
                if let Some(book) = &self.current {
                    context.log(
                        LogLevel::Info,
                        format!(
                            "pharos: book open refused id={} from=shelf why={fault:?}",
                            book.id
                        ),
                    );
                }
                self.keep_anothers(context, &format!("{fault:?}"));
                self.shelf_failed(&fault);
                return true;
            }
        }
        match std::mem::take(&mut self.job) {
            Job::Writing { received, last } => match result {
                StoreResult::ShelfWritten { name, size }
                    if Some(name) == self.current_file().as_ref() =>
                {
                    if usize::try_from(*size).ok() != Some(received) {
                        self.abandon_download(context);
                        self.say(
                            BannerLevel::Error,
                            "The book was not saved whole. Download it again.",
                        );
                    } else if last {
                        self.stored(context, received);
                    } else {
                        self.job = Job::Downloading {
                            task: None,
                            received,
                        };
                        self.fetch_piece(context);
                    }
                }
                StoreResult::Denied(_) => {
                    self.abandon_download(context);
                    self.say(
                        BannerLevel::Error,
                        "The book was not saved. Free some space and download it again.",
                    );
                }
                _ => {
                    self.job = Job::Writing { received, last };
                    return false;
                }
            },
            Job::Opening(mut local) => match local.advance(context, result) {
                ShelfProgress::Done => self.read_local(context, &local.take()),
                ShelfProgress::Failed(_) => self.damaged_copy(
                    "The downloaded book could not be loaded. Try opening it again.",
                    false,
                ),
                ShelfProgress::Moving { .. } => self.job = Job::Opening(local),
                ShelfProgress::Elsewhere => {
                    self.job = Job::Opening(local);
                    return false;
                }
            },
            Job::Removing(file) => match result {
                StoreResult::ShelfRemoved { name } if *name == file => {
                    self.forget_sync_record(context, &file);
                    self.shelf.remove(&file);
                    self.mode = Mode::List;
                    self.home_book = None;
                    self.say(BannerLevel::Success, "Download removed.");
                    self.save(context);
                }
                StoreResult::Denied(_) => {
                    self.say(BannerLevel::Error, "The download could not be removed.");
                }
                _ => {
                    self.job = Job::Removing(file);
                    return false;
                }
            },
            other => {
                self.job = other;
                return false;
            }
        }
        true
    }

    /// The file is on the shelf: record it and show it.
    fn stored(&mut self, context: &mut Context, size: usize) {
        let (Some(id), Some(file)) = (
            self.current.as_ref().map(|book| book.id.clone()),
            self.current.as_ref().and_then(Book::file),
        ) else {
            self.view.close(context);
            return;
        };
        let saved = Saved {
            id,
            file: file.clone(),
            size,
            memory: String::new(),
            owner: self.user().to_owned(),
            aside: String::new(),
        };
        if self.shelf.insert(saved) {
            self.damaged = None;
            self.notice = None;
            // An offline search finds it from now on, not only once a list
            // that holds it has loaded again.
            if let Some(book) = self.current.clone() {
                self.keep_here(std::slice::from_ref(&book));
            }
            self.save(context);
            self.open_saved(context, &file);
        } else {
            context.shelf().remove(file);
            self.say(
                BannerLevel::Error,
                "You have 64 downloaded books. Remove one first.",
            );
        }
    }

    fn read_local(&mut self, context: &mut Context, bytes: &[u8]) {
        let (Some(book), Some(saved)) = (
            self.current.clone(),
            self.current
                .as_ref()
                .and_then(|book| self.shelf.get(&book.id).cloned()),
        ) else {
            return;
        };
        let Support::Reads(kind) = book.support else {
            return;
        };
        let whole = bytes.len() == saved.size && books::is_what_it_claims(kind, bytes);
        let mut why = "not whole or not what it claims".to_owned();
        let opening = Instant::now();
        let opened = whole && {
            let memory = self.opening_memory(context, &saved);
            let result = self.view.open_bytes(context, &saved.file, bytes, memory);
            step_taken(context, "open", opening, bytes.len());
            match result {
                Ok(()) => true,
                Err(error) => {
                    why = error.to_string();
                    false
                }
            }
        };
        if opened {
            self.opened_prose(context);
        } else {
            refused(context, &book.id, kind, bytes, &why);
            self.keep_anothers(context, &why);
            self.damaged_copy(
                "The downloaded book is incomplete or unreadable. Open it again to download it.",
                true,
            );
        }
    }

    fn shelf_failed(&mut self, fault: &ShelfFault) {
        match fault {
            ShelfFault::Store(_) => self.damaged_copy(
                "The downloaded book could not be loaded. Try opening it again.",
                false,
            ),
            ShelfFault::Book(_) => self.damaged_copy(
                "The downloaded book is incomplete or unreadable. Open it again to download it.",
                true,
            ),
            ShelfFault::TooLarge { .. } => {
                self.damaged_copy("This book has more text than the reader can hold.", false);
            }
        }
    }

    fn damaged_copy(&mut self, why: &str, redownload: bool) {
        self.damaged = redownload
            .then(|| self.current.as_ref().map(|book| book.id.clone()))
            .flatten();
        self.say(BannerLevel::Error, why);
    }

    /// A task finished. `None` when it was not one of these screens'.
    pub fn task(
        &mut self,
        context: &mut Context,
        id: TaskId,
        outcome: &TaskOutcome,
    ) -> Option<Leave> {
        if let Some(leave) = self.sync_task(context, id, outcome) {
            return Some(leave);
        }
        if self.subjects_task == Some(id) {
            self.subjects_task = None;
            match outcome {
                TaskOutcome::Completed(bytes) => match filters::parse_subjects(bytes) {
                    Some(subjects) => self.subjects = Some(subjects),
                    None => self.subjects_failed = true,
                },
                TaskOutcome::Failed(TaskError::Unauthorized) => return Some(Leave::SignOut),
                TaskOutcome::Failed(_) | TaskOutcome::Cancelled => self.subjects_failed = true,
            }
            return Some(Leave::Stay);
        }
        if let Some(at) = self.reports.iter().position(|(task, ..)| *task == id) {
            let (_, book, place) = self.reports.remove(at);
            return Some(self.reported(context, &book, &place, outcome));
        }
        if let Some((task, book)) = self.place_task.clone() {
            if task == id {
                self.place_task = None;
                return Some(self.place_arrived(context, &book, outcome));
            }
        }
        if self.known_task == Some(id) {
            self.known_task = None;
            match outcome {
                TaskOutcome::Completed(bytes) => {
                    if let Some(page) = books::parse_page(bytes) {
                        self.known = page.books;
                    }
                }
                TaskOutcome::Failed(TaskError::Unauthorized) => return Some(Leave::SignOut),
                // The home screen does without them until the next try.
                TaskOutcome::Failed(_) | TaskOutcome::Cancelled => {}
            }
            return Some(Leave::Stay);
        }
        if matches!(self.opening, Opening::Loading(task) if task == id) {
            return Some(self.opening_arrived(outcome));
        }
        if let Some((task, start)) = self.list_task {
            if task == id {
                self.list_task = None;
                let before = if start == 0 {
                    0
                } else {
                    self.list.entries.len()
                };
                let leave = self.listed(context, start, outcome);
                // The whole list, so every letter is there to jump to; a
                // block that added nothing ends it rather than asking again.
                let loaded = self.list.entries.len();
                if leave == Leave::Stay && loaded > before && loaded < self.list.total {
                    self.load_list(context, loaded);
                }
                return Some(leave);
            }
        }
        if let Job::Downloading { task, .. } = &self.job {
            if *task == Some(id) {
                return Some(self.piece(context, outcome));
            }
        }
        // A page book prepares its next page on a wake of its own.
        if self.comic.woke(context, id, outcome) {
            return Some(Leave::Stay);
        }
        (self.view.woke(context, id, outcome) != Step::Elsewhere).then_some(Leave::Stay)
    }

    fn listed(&mut self, context: &mut Context, start: usize, outcome: &TaskOutcome) -> Leave {
        let searched = if start == 0 {
            self.narrow.search.clone()
        } else {
            None
        };
        let log = |context: &mut Context, results, outcome, reason: &str| {
            if let Some(term) = &searched {
                context.log(
                    LogLevel::Info,
                    search::log_line("books", term, results, outcome, reason),
                );
            }
        };
        match outcome {
            TaskOutcome::Completed(bytes) => {
                if let Some(page) = books::parse_page(bytes) {
                    if start == 0 {
                        self.list.restart();
                    }
                    let found = if page.total == 0 {
                        search::Outcome::Empty
                    } else {
                        search::Outcome::Found
                    };
                    log(context, page.total, found, "pharos answered");
                    self.keep_here(&page.books);
                    let sent = page.books.len();
                    self.list
                        .take_block(start, sent, page.total, page.books, usize::MAX);
                } else {
                    log(context, 0, search::Outcome::Failed, "unreadable reply");
                    self.list_failed = Some("Pharos sent a list this app could not read.".into());
                }
            }
            TaskOutcome::Failed(TaskError::Unauthorized) => return Leave::SignOut,
            TaskOutcome::Failed(TaskError::Offline) if searched.is_some() => {
                let count = self.search_here();
                log(
                    context,
                    count,
                    search::Outcome::Offline,
                    &format!("task error Offline: searched {count} downloaded books"),
                );
            }
            TaskOutcome::Failed(error) => {
                log(
                    context,
                    0,
                    search::Outcome::Failed,
                    &format!("task error {error:?}"),
                );
                // A later block failing in the background keeps what loaded.
                if start == 0 {
                    self.list_failed = Some(task_words(*error).to_owned());
                }
            }
            TaskOutcome::Cancelled => {}
        }
        Leave::Stay
    }

    /// Keeps pharos's description of each downloaded book in `books`, for
    /// a search made offline.
    fn keep_here(&mut self, books: &[Book]) {
        let downloaded: Vec<&Book> = books.iter().filter(|book| self.downloaded(book)).collect();
        for book in downloaded {
            self.here.retain(|held| held.id != book.id);
            self.here.push(book.clone());
        }
        let kept = &self.shelf;
        self.here.retain(|held| kept.get(&held.id).is_some());
        let over = self.here.len().saturating_sub(books::MAX_DOWNLOADED);
        self.here.drain(..over);
    }

    /// Offline: the downloaded books whose title or author holds every word
    /// of the search, listed in its place with the offline notice. How many.
    fn search_here(&mut self) -> usize {
        let Some(term) = self.narrow.search.clone() else {
            return 0;
        };
        let mut found: Vec<Book> = Vec::new();
        for book in self.here.iter().chain(&self.known) {
            if self.shelf.get(&book.id).is_some()
                && !found.iter().any(|held| held.id == book.id)
                && search::matches(&term, &[&book.title, &book.author])
            {
                found.push(book.clone());
            }
        }
        let count = found.len();
        self.list.restart();
        self.list.take_block(0, count, count, found, usize::MAX);
        self.say(BannerLevel::Attention, search::OFFLINE);
        count
    }

    fn piece(&mut self, context: &mut Context, outcome: &TaskOutcome) -> Leave {
        let started = Instant::now();
        let Job::Downloading { received, .. } = std::mem::take(&mut self.job) else {
            return Leave::Stay;
        };
        let held = received;
        match outcome {
            TaskOutcome::Completed(piece) => match books::after_piece(
                self.current_kind().unwrap_or(Kind::Text),
                received,
                piece.len(),
            ) {
                Piece::TooBig => {
                    self.abandon_download(context);
                    let kind = self.current_kind().unwrap_or(Kind::Text);
                    self.say(BannerLevel::Error, kind.too_big());
                }
                next => self.write_piece(context, received, piece, next == Piece::Whole),
            },
            TaskOutcome::Failed(TaskError::Unauthorized) => {
                self.abandon_download(context);
                return Leave::SignOut;
            }
            TaskOutcome::Failed(error) => {
                self.abandon_download(context);
                self.say(BannerLevel::Error, task_words(*error));
            }
            TaskOutcome::Cancelled => {
                self.abandon_download(context);
                self.say(BannerLevel::Info, "Download cancelled.");
            }
        }
        step_taken(context, "piece", started, held);
        Leave::Stay
    }

    /// Sends one fetched piece to the shelf, after checking that the first
    /// piece starts the way the promised format does.
    fn write_piece(&mut self, context: &mut Context, received: usize, piece: &[u8], last: bool) {
        let (Some(book), Some(file)) = (self.current.as_ref(), self.current_file()) else {
            return;
        };
        let Support::Reads(kind) = book.support else {
            return;
        };
        if received == 0 && !books::is_what_it_claims(kind, piece) {
            refused(context, &book.id, kind, piece, "not what it claims");
            let why = if book.kindle {
                "Pharos couldn't convert this Kindle book to an EPUB. It may be locked with DRM."
                    .to_owned()
            } else {
                format!(
                    "Pharos sent a file this reader can't open as {}.",
                    kind_words(kind)
                )
            };
            self.say(BannerLevel::Error, why);
            return;
        }
        let (Ok(offset), Some(after)) = (
            u32::try_from(received),
            received
                .checked_add(piece.len())
                .filter(|after| u32::try_from(*after).is_ok()),
        ) else {
            self.abandon_download(context);
            self.say(BannerLevel::Error, kind.too_big());
            return;
        };
        context.shelf().write(file, offset, piece.to_vec(), last);
        self.job = Job::Writing {
            received: after,
            last,
        };
    }

    /// Drops whatever part of the book reached the shelf, so a half-written
    /// copy does not hold space the next download needs.
    fn abandon_download(&mut self, context: &mut Context) {
        self.job = Job::Idle;
        if let Some(file) = self.current_file() {
            context.shelf().remove(file);
        }
    }

    fn current_file(&self) -> Option<String> {
        self.current.as_ref().and_then(Book::file)
    }

    fn current_kind(&self) -> Option<Kind> {
        match self.current.as_ref()?.support {
            Support::Reads(kind) => Some(kind),
            Support::Cannot(_) => None,
        }
    }

    /// Opens a saved book: an EPUB straight off the shelf, anything else
    /// read back whole first.
    fn open_saved(&mut self, context: &mut Context, file: &str) {
        if self.current_kind() == Some(Kind::Pages) {
            let (title, memory) = self.current.as_ref().map_or_else(
                || ("Book".to_owned(), None),
                |book| {
                    let memory = self
                        .shelf
                        .get(&book.id)
                        .map(|saved| saved.memory.clone().into_bytes())
                        .filter(|memory| !memory.is_empty());
                    (book.title.clone(), memory)
                },
            );
            self.comic.open(context, file, &title, memory);
            self.job = Job::OpeningShelf(Instant::now());
            return;
        }
        if self.current_kind() == Some(Kind::Epub) {
            let memory = self
                .current
                .as_ref()
                .and_then(|book| self.shelf.get(&book.id))
                .cloned()
                .map(|saved| self.opening_memory(context, &saved))
                .unwrap_or_default();
            self.view.open_shelf(context, file, memory);
            self.job = Job::OpeningShelf(Instant::now());
            return;
        }
        let mut local = ShelfDownload::new(file).at_most(books::MAX_BYTES);
        local.start(context);
        self.job = Job::Opening(local);
    }

    fn fetch_piece(&mut self, context: &mut Context) {
        let Job::Downloading { received, .. } = &self.job else {
            return;
        };
        let (Some(book), Ok(offset)) = (&self.current, u32::try_from(*received)) else {
            self.job = Job::Idle;
            return;
        };
        let url = if book.support == Support::Reads(Kind::Pages) {
            let metrics = context.metrics();
            books::pages_url(
                &self.server,
                &book.id,
                u32::try_from(metrics.width.min(metrics.height)).unwrap_or(1),
                u32::try_from(metrics.width.max(metrics.height)).unwrap_or(1),
                context.panel_shows_colour(),
            )
        } else {
            books::download_url(&self.server, &book.id)
        };
        let task = context.spawn(Task::Fetch {
            url,
            offset,
            max_bytes: books::CHUNK,
            credential: None,
            headers: self.headers(),
        });
        if task.is_none() {
            self.abandon_download(context);
            self.say(
                BannerLevel::Error,
                "The download could not start. Try again.",
            );
        } else if let Job::Downloading { task: slot, .. } = &mut self.job {
            *slot = task;
        }
    }

    /// A tap or a key. `Leave::Back` returns to the albums.
    pub fn action(&mut self, context: &mut Context, action: ActionId) -> Leave {
        if self.opened {
            self.act_in_book(context, action);
            if !self.opened && std::mem::take(&mut self.from_home) {
                return Leave::Back;
            }
            return Leave::Stay;
        }
        if action == action_id("books-cancel") {
            match std::mem::take(&mut self.job) {
                Job::Downloading { task, .. } => {
                    if let Some(task) = task {
                        context.cancel(task);
                    }
                    self.abandon_download(context);
                    self.say(BannerLevel::Info, "Download cancelled.");
                }
                Job::Writing { .. } => {
                    self.abandon_download(context);
                    self.say(BannerLevel::Info, "Download cancelled.");
                }
                other => self.job = other,
            }
            return Leave::Stay;
        }
        if self.busy() {
            return Leave::Stay;
        }
        if self.search_action(context, action) {
            return Leave::Stay;
        }
        if self.pick_letter(context, action) {
            return Leave::Stay;
        }
        if self.filter_action(context, action) {
            return Leave::Stay;
        }
        if action == ActionId::BACK {
            self.mode = match self.mode {
                Mode::List => return Leave::Back,
                Mode::Menu(_) if self.home_book.is_some() => {
                    self.home_book = None;
                    self.from_home = false;
                    self.drop_opening(context);
                    return Leave::Back;
                }
                Mode::Menu(_) | Mode::Filter | Mode::Subjects(_) => Mode::List,
                Mode::About { index, .. } => Mode::Menu(index),
                Mode::Opening { index, .. } => {
                    // A request still out is not wanted once the page is left.
                    if let Opening::Loading(task) = self.opening {
                        context.cancel(task);
                        self.opening = Opening::None;
                    }
                    Mode::Menu(index)
                }
            };
            if !matches!(self.mode, Mode::Menu(_)) {
                self.drop_opening(context);
            }
        } else if action == action_id("books-retry") {
            self.list_failed = None;
            self.load_list(context, 0);
        } else if action == action_id("books-reload") {
            self.load = Load::Loading;
            context.store().load(books::KEY);
        } else if action == action_id("books-page-next") {
            self.turn(context, true);
        } else if action == action_id("books-page-back") {
            self.turn(context, false);
        } else if action == action_id("book-read") {
            let started = Instant::now();
            if let Mode::Menu(index) = self.mode {
                match self.home_book.take() {
                    Some(book) => self.begin_book(context, book),
                    None => self.begin(context, index),
                }
            }
            step_taken(context, "read-tap", started, 0);
        } else if action == action_id("book-remove") {
            self.remove(context);
        } else if action == action_id("book-about") {
            if let Mode::Menu(index) = self.mode {
                self.mode = Mode::About { index, page: 0 };
            }
        } else if action == action_id("book-opening") {
            if let Mode::Menu(index) = self.mode {
                self.read_opening(context, index);
            }
        } else if action == action_id("book-about-next") || action == action_id("book-opening-next")
        {
            self.turn_pager(context, true);
        } else if action == action_id("book-about-back") || action == action_id("book-opening-back")
        {
            self.turn_pager(context, false);
        } else {
            self.row_action(context, action);
        }
        Leave::Stay
    }

    fn row_action(&mut self, context: &mut Context, action: ActionId) {
        for index in self.list.page_indices(context) {
            if action == action_id(&format!("book-{index}"))
                || action == action_id(&format!("book-menu-{index}"))
            {
                self.notice = None;
                self.mode = Mode::Menu(index);
            }
        }
    }

    fn turn(&mut self, context: &mut Context, forward: bool) {
        self.list.turn(context, forward);
        let per_page = self.list.per_page(context).max(1);
        // Fetch the next block before the reader reaches the end of this one.
        let loaded = self.list.entries.len();
        if loaded < self.list.total && (self.list.page_number() + 2) * per_page >= loaded {
            self.load_list(context, loaded);
        }
    }

    /// Turns the page of the description or of the opening.
    fn turn_pager(&mut self, context: &Context, forward: bool) {
        let (index, page, pages) = match self.mode {
            Mode::About { index, page } => {
                let Some(book) = self.detail_book(index) else {
                    return;
                };
                (index, page, about::page_count(context, &book.overview))
            }
            Mode::Opening { index, page } => {
                let Opening::Ready(text) = &self.opening else {
                    return;
                };
                (index, page, about::page_count(context, text))
            }
            _ => return,
        };
        let page = if forward {
            (page + 1).min(pages.saturating_sub(1))
        } else {
            page.saturating_sub(1)
        };
        self.mode = match self.mode {
            Mode::Opening { .. } => Mode::Opening { index, page },
            _ => Mode::About { index, page },
        };
    }

    /// Asks pharos for the opening of the book at `index`, and shows its
    /// pages when it comes. One already fetched for this page is shown again.
    fn read_opening(&mut self, context: &mut Context, index: usize) {
        self.notice = None;
        if matches!(self.opening, Opening::Ready(_)) {
            self.mode = Mode::Opening { index, page: 0 };
            return;
        }
        let Some(book) = self.detail_book(index) else {
            return;
        };
        let url = books::opening_url(&self.server, &book.id);
        let task = context.spawn(Task::Fetch {
            url,
            offset: 0,
            max_bytes: MAX_OPENING,
            credential: None,
            headers: self.headers(),
        });
        match task {
            Some(task) => {
                self.opening = Opening::Loading(task);
                self.mode = Mode::Opening { index, page: 0 };
            }
            None => self.say(BannerLevel::Error, "The opening could not be requested."),
        }
    }

    /// Forgets the opening, cancelling a request still out.
    fn drop_opening(&mut self, context: &mut Context) {
        if let Opening::Loading(task) = std::mem::take(&mut self.opening) {
            context.cancel(task);
        }
    }

    /// The answer to asking for the opening. The text is kept for the
    /// pager; a failure returns to the detail page with the reason.
    fn opening_arrived(&mut self, outcome: &TaskOutcome) -> Leave {
        self.opening = Opening::None;
        let failure = match outcome {
            TaskOutcome::Completed(bytes) => {
                let text = String::from_utf8_lossy(bytes).into_owned();
                if text.trim().is_empty() {
                    Some((BannerLevel::Attention, NO_OPENING))
                } else {
                    self.opening = Opening::Ready(text);
                    None
                }
            }
            TaskOutcome::Failed(TaskError::Unauthorized) => return Leave::SignOut,
            TaskOutcome::Failed(TaskError::NotFound) => Some((BannerLevel::Attention, NO_OPENING)),
            TaskOutcome::Failed(error) => Some((BannerLevel::Error, task_words(*error))),
            TaskOutcome::Cancelled => return Leave::Stay,
        };
        if let Some((level, words)) = failure {
            if let Mode::Opening { index, .. } = self.mode {
                self.mode = Mode::Menu(index);
            }
            self.say(level, words);
        }
        Leave::Stay
    }

    /// Opens the book at `index`, downloading it first if it is not here.
    fn begin(&mut self, context: &mut Context, index: usize) {
        if let Some(book) = self.list.entries.get(index).cloned() {
            self.begin_book(context, book);
        }
    }

    /// Opens `book`, downloading it first if it is not here.
    fn begin_book(&mut self, context: &mut Context, book: Book) {
        self.drop_opening(context);
        self.mode = Mode::List;
        self.notice = None;
        if let Support::Cannot(why) = book.support {
            self.say(BannerLevel::Attention, why);
            return;
        }
        let Some(file) = book.file() else {
            self.say(
                BannerLevel::Error,
                "This book can't be stored on the reader.",
            );
            return;
        };
        match self.load {
            Load::Ready => {}
            Load::Blocked => {
                self.say(
                    BannerLevel::Error,
                    "Your downloaded books could not be read. Try again first.",
                );
                return;
            }
            Load::Loading | Load::Unloaded => {
                self.say(BannerLevel::Attention, "Still loading your downloads.");
                return;
            }
        }
        let known = self.shelf.get(&book.id).is_some();
        let here = known && self.damaged.as_deref() != Some(&book.id);
        self.current = Some(book);
        if here {
            self.open_saved(context, &file);
        } else if !known && self.shelf.saved.len() >= books::MAX_DOWNLOADED {
            self.say(
                BannerLevel::Error,
                "You have 64 downloaded books. Remove one first.",
            );
        } else {
            self.job = Job::Downloading {
                task: None,
                received: 0,
            };
            self.fetch_piece(context);
        }
    }

    fn remove(&mut self, context: &mut Context) {
        let Mode::Menu(index) = self.mode else {
            return;
        };
        let Some(saved) = self
            .detail_book(index)
            .and_then(|book| self.shelf.get(&book.id))
            .cloned()
        else {
            return;
        };
        self.drop_sync(context, &saved.id);
        context.shelf().remove(saved.file.clone());
        self.job = Job::Removing(saved.file);
    }

    fn act_in_book(&mut self, context: &mut Context, action: ActionId) {
        if self.offer.is_some() {
            self.answer_offer(context, action);
            return;
        }
        if self.comic.is_open() {
            let before = self.comic.memory();
            match self.comic.act(context, action) {
                Some(ComicOutcome::Exit) => self.close_book(context),
                Some(ComicOutcome::RetrySave) => {
                    let _ = self.keep_place(context);
                }
                // The place is kept as it moves, as a prose book's is.
                Some(_) if self.comic.memory() != before => {
                    let _ = self.keep_place(context);
                }
                _ => {}
            }
            return;
        }
        match self.view.act(context, action) {
            None if action == ActionId::BACK => self.close_book(context),
            Some(Outcome::Close) => self.close_book(context),
            Some(Outcome::Save) => {
                let _ = self.keep_place(context);
            }
            Some(Outcome::Light(level)) => {
                context.device().set_frontlight(level);
                self.keep_place(context);
            }
            _ => {}
        }
    }

    fn close_book(&mut self, context: &mut Context) {
        self.keep(context, true);
        let was_prose = self.view.memory().is_some();
        if let Some((task, _)) = self.place_task.take() {
            context.cancel(task);
        }
        self.offer = None;
        self.last_sent = None;
        self.opened_place = None;
        self.moved_since_open = false;
        self.kept_place = None;
        self.view.close(context);
        self.comic.close(context);
        self.opened = false;
        // Leaving a book sends what was marked in it, from the place kept
        // just now (V1589).
        if was_prose {
            self.sync_current(context, Trigger::Leave);
        }
    }

    /// Keeps where the reader is, and the marks, as the signed-in
    /// account's. The number of the shelf write that holds them.
    fn keep_place(&mut self, context: &mut Context) -> Option<u64> {
        self.keep(context, false)
    }

    /// As [`Reading::keep_place`], and tells Pharos where a prose book is
    /// (`closing` sends whatever has not been sent, however recently the
    /// last one went).
    fn keep(&mut self, context: &mut Context, closing: bool) -> Option<u64> {
        let book = self.current.as_ref()?.id.clone();
        let now = (self.wall)();
        let (encoded, (moved, due)) = if let Some(memory) = self.comic.memory() {
            (String::from_utf8(memory).unwrap_or_default(), (false, None))
        } else {
            let encoded = String::from_utf8(self.view.memory()?.encode()).unwrap_or_default();
            (encoded, self.due_place(&book, now, closing))
        };
        let owner = self.user().to_owned();
        let bytes = encoded.len();
        // Only a move is a newer reading here: a keep where the book already
        // was (marks pulled at open, a close with no turn) leaves the time,
        // or a further place read elsewhere since would look older.
        if moved {
            self.shelf.places.saved(&owner, &book, now);
        }
        let remembered = self.shelf.remember(&book, encoded, &owner);
        if remembered {
            self.unkept.remove(&book);
        } else if bytes > books::MAX_MEMORY && self.unkept.insert(book.clone(), bytes).is_none() {
            // The memory kept before stays on the shelf, marks and all:
            // never an empty one, which the leave sync would read as every
            // mark deleted and delete on pharos.
            context.log(
                LogLevel::Warn,
                format!(
                    "pharos: book memory book={book} outcome=refused bytes={bytes} cap={} \
                     reason=too many marks to keep: the place and marks kept before stay",
                    books::MAX_MEMORY
                ),
            );
            self.say(
                BannerLevel::Error,
                "This book has more marks than the reader can keep. Your newest place and \
                 marks in it were not saved.",
            );
        }
        // One write holds the memory, the note and the place to send; when
        // the memory is refused it still holds the place to send, so a send
        // that fails offline outlives a restart.
        let write = if remembered || moved || due.is_some() {
            self.save(context)
        } else {
            None
        };
        // The place goes to Pharos even when the marks were too many to keep.
        if let Some(place) = due {
            self.post_place(context, &book, place);
        }
        write.filter(|_| remembered)
    }

    /// Whether the open prose book moved since it was last kept, and the
    /// place to tell Pharos, when it moved and the last telling is not too
    /// recent; kept for sending at once. Page books are not told: their
    /// viewer gives no page count to measure by.
    fn due_place(&mut self, id: &str, now: u64, closing: bool) -> (bool, Option<Place>) {
        let Some(reader) = self.view.reader() else {
            return (false, None);
        };
        // This app never marks a book truncated: it opens whole files only.
        let fraction = place_sync::fraction_of(
            reader.page_number(),
            reader.page_count(),
            reader.can_go_forward(),
            false,
        );
        let mut place = Place::new(place_sync::locator(reader.memory()), fraction, now);
        let kept = self
            .kept_place
            .as_ref()
            .filter(|(kept, locator, _)| kept == id && *locator == place.locator);
        let moved = kept.is_none();
        if let Some(&(_, _, reached)) = kept {
            // Still where it was reached: a reading of then, not of now,
            // so a later send cannot pass an older place off as newer.
            if reached > 0 {
                place.read_at = reached;
            }
        } else {
            self.kept_place = Some((id.to_owned(), place.locator.clone(), now));
        }
        // Any place but the opening one counts as a move, before the checks
        // below return: a move to where a flush sent last is one too.
        let unmoved = self
            .opened_place
            .as_ref()
            .is_some_and(|(opened, locator)| opened == id && *locator == place.locator);
        if !unmoved {
            self.moved_since_open = true;
        }
        let last = self.last_sent.as_ref().filter(|(sent, ..)| sent == id);
        // Where the last send was, with no move since and nothing of this
        // book waiting to send: nothing new. A move back there is a new
        // reading, and so is one kept since that last send and still
        // waiting (too soon, or a close after it): both are sent as any
        // other, at the time they were reached (CR #1626).
        let user = self.user().to_owned();
        if let Some((_, sent_at, locator)) = last {
            // Waiting: kept here since that send, not the send itself
            // still in flight (that one was reached by the time it went).
            let waiting = self.shelf.places.pending_for(&user).any(|pending| {
                pending.id == id
                    && (pending.place.locator != *locator || pending.place.read_at > *sent_at)
            });
            if !moved && !waiting && *locator == place.locator {
                return (moved, None);
            }
        }
        if unmoved && !self.moved_since_open {
            return (moved, None);
        }
        // The place is kept to send either way, so a restart sends the
        // newest one (FR-105); only the send waits out the throttle.
        let user = self.user().to_owned();
        self.shelf.places.queue(&user, id, place.clone());
        if !closing && self.throttled(id, now) {
            return (moved, None);
        }
        self.last_sent = Some((id.to_owned(), now, place.locator.clone()));
        (moved, Some(place))
    }

    /// Whether a place of `id` went to Pharos under [`place_sync::EVERY_MS`]
    /// ago: the next waits, kept, for a close or the next flush after.
    fn throttled(&self, id: &str, now: u64) -> bool {
        self.last_sent.as_ref().is_some_and(|(sent, at, _)| {
            sent == id && now.saturating_sub(*at) < place_sync::EVERY_MS
        })
    }

    /// Sends one place. `false` when no request could be made now; the place
    /// stays kept.
    fn post_place(&mut self, context: &mut Context, id: &str, place: Place) -> bool {
        if self.account.is_none() {
            return false;
        }
        let task = context.spawn(Task::Post {
            url: books::place_url(&self.server, id),
            body: place.body(),
            content_type: "application/json".to_owned(),
            credential: None,
            headers: self.headers(),
            max_bytes: MAX_JSON,
        });
        if let Some(task) = task {
            self.reports.push((task, id.to_owned(), place));
            true
        } else {
            context.log(
                LogLevel::Info,
                format!(
                    "pharos: read place id={id} fraction={:.2} verdict=failed why=no_lane kept=true",
                    place.fraction()
                ),
            );
            false
        }
    }

    /// Sends again the places kept, after a call to Pharos worked or the
    /// app started.
    pub fn flush(&mut self, context: &mut Context) {
        if self.load != Load::Ready || self.account.is_none() {
            return;
        }
        let user = self.user().to_owned();
        let now = (self.wall)();
        let waiting: Vec<_> = self
            .shelf
            .places
            .pending_for(&user)
            .filter(|pending| !self.reports.iter().any(|(_, id, _)| *id == pending.id))
            .filter(|pending| !self.throttled(&pending.id, now))
            .cloned()
            .collect();
        let open = self.current.as_ref().map(|book| book.id.clone());
        for pending in waiting {
            let locator = pending.place.locator.clone();
            if self.reports.len() >= MAX_SENDING
                || !self.post_place(context, &pending.id, pending.place)
            {
                break;
            }
            // The open book's place went: the throttle and the turn-back
            // check count from this send (CR #1626).
            if open.as_deref() == Some(pending.id.as_str()) {
                self.last_sent = Some((pending.id, now, locator));
            }
        }
    }

    /// Pharos answered, or did not, for a place sent.
    fn reported(
        &mut self,
        context: &mut Context,
        book: &str,
        place: &Place,
        outcome: &TaskOutcome,
    ) -> Leave {
        let fraction = place.fraction();
        let verdict = match outcome {
            TaskOutcome::Completed(bytes) => match place_sync::parse_answer(bytes) {
                Some(answer) if !answer.stored => "older",
                _ => "stored",
            },
            // Pharos refuses what it will never take (a bad place, not a
            // book) and no longer knows a book that is gone: both are dropped.
            TaskOutcome::Failed(TaskError::NotFound) => "refused",
            TaskOutcome::Failed(TaskError::Unauthorized) => return Leave::SignOut,
            TaskOutcome::Failed(_) | TaskOutcome::Cancelled => "failed",
        };
        let kept = verdict == "failed";
        context.log(
            LogLevel::Info,
            format!("pharos: read place id={book} fraction={fraction:.2} verdict={verdict}"),
        );
        let user = self.user().to_owned();
        if !kept && self.shelf.places.settle(&user, book, place) {
            self.save(context);
        }
        if matches!(outcome, TaskOutcome::Completed(_)) {
            self.flush(context);
        }
        Leave::Stay
    }

    /// Asks Pharos where the book just opened was read to (FR-106).
    fn ask_place(&mut self, context: &mut Context) {
        self.offer = None;
        self.last_sent = None;
        if let Some((task, _)) = self.place_task.take() {
            context.cancel(task);
        }
        let (Some(book), true) = (&self.current, self.view.is_open()) else {
            return;
        };
        let id = book.id.clone();
        // The place it opened at is Pharos's already, or older than it: only
        // a move from there is told (a keep with no move, as after marks
        // pulled at open, would send an old place as a new one).
        self.opened_place = self
            .view
            .reader()
            .map(|reader| (id.clone(), place_sync::locator(reader.memory())));
        let user = self.user().to_owned();
        let reached = self
            .shelf
            .places
            .note(&user, &id)
            .map_or(0, |note| note.saved_at);
        self.moved_since_open = false;
        self.kept_place = self
            .opened_place
            .clone()
            .map(|(book, locator)| (book, locator, reached));
        if self.account.is_none() {
            return;
        }
        let task = context.spawn(Task::Fetch {
            url: books::place_url(&self.server, &id),
            offset: 0,
            max_bytes: MAX_JSON,
            credential: None,
            headers: self.headers(),
        });
        self.place_task = task.map(|task| (task, id));
    }

    /// Pharos's place for the open book arrived: offer it when it is
    /// clearly further on and newer than what this reader last saved.
    fn place_arrived(&mut self, context: &mut Context, book: &str, outcome: &TaskOutcome) -> Leave {
        let bytes = match outcome {
            TaskOutcome::Completed(bytes) => bytes,
            TaskOutcome::Failed(TaskError::Unauthorized) => return Leave::SignOut,
            TaskOutcome::Failed(_) | TaskOutcome::Cancelled => return Leave::Stay,
        };
        self.flush(context);
        let Some(answer) = place_sync::parse_answer(bytes) else {
            context.log(
                LogLevel::Info,
                format!("pharos: read place id={book} verdict=none"),
            );
            return Leave::Stay;
        };
        let open_here = self.opened && self.current.as_ref().is_some_and(|b| b.id == book);
        let Some(reader) = self.view.reader().filter(|_| open_here) else {
            return Leave::Stay;
        };
        let own = place_sync::fraction_of(
            reader.page_number(),
            reader.page_count(),
            reader.can_go_forward(),
            false,
        );
        let note = self.shelf.places.note(self.user(), book);
        let (saved_at, answered) = note.map_or((0, 0), |note| (note.saved_at, note.answered));
        let offered = place_sync::worth_offering(&answer, own, saved_at, answered);
        let verdict = if offered {
            "offered"
        } else if answer.read_at <= answered {
            "answered_before"
        } else if answer.fraction <= own + place_sync::AHEAD {
            "nearer"
        } else {
            "not_newer"
        };
        context.log(
            LogLevel::Info,
            format!(
                "pharos: read place id={book} fraction={:.2} own={own:.2} verdict={verdict}",
                answer.fraction
            ),
        );
        if offered {
            self.offer = Some((book.to_owned(), answer));
        }
        Leave::Stay
    }

    /// An action while Pharos's place is on offer: Go moves there, Stay (or
    /// Back) stays. Nothing else is taken, and the book never moves unasked.
    fn answer_offer(&mut self, context: &mut Context, action: ActionId) {
        let go = action == action_id("book-place-go");
        if !go && action != action_id("book-place-stay") && action != ActionId::BACK {
            return;
        }
        let Some((book, answer)) = self.offer.take() else {
            return;
        };
        let user = self.user().to_owned();
        self.shelf.places.answered(&user, &book, answer.read_at);
        if go {
            self.go_to_place(context, &answer);
            context.log(
                LogLevel::Info,
                format!(
                    "pharos: read place id={book} fraction={:.2} verdict=went",
                    answer.fraction
                ),
            );
            self.keep_place(context);
        } else {
            context.log(
                LogLevel::Info,
                format!("pharos: read place id={book} verdict=stayed"),
            );
            self.save(context);
        }
    }

    /// Moves the open book to Pharos's place: a locator this reader wrote
    /// names the place exactly, any other goes to the page at that fraction.
    fn go_to_place(&mut self, context: &mut Context, answer: &Answer) {
        if let Some((at, within)) = place_sync::parse_locator(&answer.locator) {
            if let Some(mut memory) = self.view.memory().cloned() {
                memory.at = at;
                memory.within = within;
                self.view.restore(context, memory);
            }
            return;
        }
        let Some(reader) = self.view.reader_mut() else {
            return;
        };
        let count = reader.page_count();
        if count == 0 {
            return;
        }
        // The page `fraction_of` would call this fraction.
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let target = ((answer.fraction * count as f32).floor() as usize).min(count - 1);
        while reader.page_number() - 1 < target && reader.forward() {}
        while reader.page_number() - 1 > target && reader.backward() {}
        let memory = reader.memory().clone();
        self.view.restore(context, memory);
    }

    /// The signed-in account's user id; empty when signed out.
    fn user(&self) -> &str {
        self.account
            .as_ref()
            .map_or("", |account| account.user_id.as_str())
    }

    /// What `saved` opens with for the signed-in account: its place, and
    /// its marks when they are this account's. Another account's marks, and
    /// marks of no account on record, are neither shown nor synced into
    /// this one (V1589), and the record of the last sync is not this
    /// memory's, so it is ignored. The shelf is left as it is until the book
    /// is open ([`Reading::now_open`]), so an open that fails takes nothing
    /// from the other account. Marks of no account are set aside by the
    /// shelf when this account's memory is saved over them.
    fn opening_memory(&mut self, context: &mut Context, saved: &Saved) -> Memory {
        let memory = Memory::decode(saved.memory.as_bytes());
        // What opens is the memory the shelf kept, which fits: one refused
        // since is gone, so it holds no sync back.
        if let Some(bytes) = self.unkept.remove(&saved.id) {
            context.log(
                LogLevel::Info,
                format!(
                    "pharos: book memory book={} outcome=restored bytes={} \
                     reason=opened with the memory kept before; the refused one of {bytes} \
                     bytes is gone",
                    saved.id,
                    saved.memory.len()
                ),
            );
        }
        if saved.marks_are(self.user()) {
            return memory;
        }
        let marks = sync::device_marks(&memory).len();
        let verdict = if !saved.owner.is_empty() {
            Some("outcome=left reason=another account's")
        } else if marks > 0 {
            Some("outcome=kept_aside reason=no owner on record")
        } else {
            None
        };
        if let Some(verdict) = verdict {
            context.log(
                LogLevel::Info,
                format!(
                    "pharos: annotation marks book={} {verdict} marks={marks}",
                    saved.id
                ),
            );
        }
        self.claimed.insert(saved.id.clone());
        self.baselines.remove(&saved.id);
        if saved.owner.is_empty() {
            // No account's record to protect.
            if let Some(key) = sync::record_key(&saved.id) {
                context.store().forget(key);
            }
        }
        sync::without_marks(memory)
    }

    /// The open book, if the shelf still holds it as another account's,
    /// whose marks [`Reading::opening_memory`] took off what was opened.
    fn anothers_book(&self) -> Option<&Saved> {
        let id = &self.current.as_ref()?.id;
        self.shelf
            .get(id)
            .filter(|saved| !saved.owner.is_empty() && saved.owner != self.user())
    }

    /// An open failed with another account's memory on the shelf: it and its
    /// sync record stay as they were.
    fn keep_anothers(&self, context: &mut Context, why: &str) {
        if let Some(saved) = self.anothers_book() {
            context.log(
                LogLevel::Info,
                format!(
                    "pharos: annotation sync record book={} outcome=kept \
                     reason=the book did not open, so the shelf stays the other account's: {why}",
                    saved.id
                ),
            );
        }
    }

    /// Puts `memory`, another account's marks taken off, on the shelf as
    /// this account's, and leaves that account's sync record to be forgotten
    /// once the write holding it lands.
    fn hand_over(&mut self, context: &mut Context, book: &str, memory: &Memory) {
        let encoded = String::from_utf8(memory.encode()).unwrap_or_default();
        let owner = self.user().to_owned();
        let write = if self.shelf.set_memory(book, encoded, &owner) {
            self.save(context)
        } else {
            None
        };
        let reason = if let Some(write) = write {
            self.handoffs.retain(|(held, _)| held != book);
            self.handoffs.push((book.to_owned(), write));
            format!("waits for shelf write {write} handing its memory to this account")
        } else {
            "the shelf record cannot be written".to_owned()
        };
        context.log(
            LogLevel::Info,
            format!("pharos: annotation sync record book={book} outcome=kept reason={reason}"),
        );
    }
}

/// The most bytes of one page of a book's annotation list taken: the
/// runtime's fetch cap. A page of [`sync::PAGE`] stays well under it.
const MAX_SYNC_LIST: u32 = 4 * 1024 * 1024;

/// Keeping a book's bookmarks, highlights and notes in step with pharos
/// (spec 051 FR-905, FR-504; V1589). See [`sync`] for how a deletion is told
/// apart from a mark never synced, and how locators are kept apart.
impl Reading {
    /// A prose book opened: shown, its marks synced, and Pharos asked
    /// where it was read to (FR-106).
    fn opened_prose(&mut self, context: &mut Context) {
        self.now_open(context);
        self.ask_place(context);
    }

    /// A prose book is open: it is shown, and its marks are synced.
    fn now_open(&mut self, context: &mut Context) {
        self.opened = true;
        self.notice = None;
        if let Some(book) = self.anothers_book().map(|saved| saved.id.clone()) {
            if let Some(memory) = self.view.memory().cloned() {
                self.hand_over(context, &book, &memory);
            }
        }
        self.sync_current(context, Trigger::Open);
    }

    /// Syncs the marks of the book open or just left, if the reader keeps
    /// marks in it: a page book (a PDF or a comic) has none.
    fn sync_current(&mut self, context: &mut Context, trigger: Trigger) {
        let Some(book) = self.current.as_ref().map(|book| book.id.clone()) else {
            return;
        };
        if self.current_kind() == Some(Kind::Pages) {
            return;
        }
        self.start_sync(context, book, trigger);
    }

    fn sync_log(
        context: &mut Context,
        book: &str,
        trigger: Trigger,
        tally: &Tally,
        outcome: sync::Outcome,
        reason: &str,
    ) {
        context.log(
            LogLevel::Info,
            sync::log_line(book, trigger, tally, outcome, reason),
        );
    }

    fn start_sync(&mut self, context: &mut Context, book: String, trigger: Trigger) {
        if let Some(running) = &self.sync {
            // One at a time. A second ask for a book waiting replaces its
            // first; another book's never does, or its marks stay unsent.
            context.log(
                LogLevel::Info,
                format!(
                    "pharos: annotation sync queued book={book} trigger={} \
                     reason=a sync of book {} is running",
                    trigger.label(),
                    running.book
                ),
            );
            if let Some(waiting) = self.sync_queue.iter_mut().find(|(next, _)| *next == book) {
                waiting.1 = trigger;
            } else {
                self.sync_queue.push_back((book, trigger));
            }
            return;
        }
        let skipped = |context: &mut Context, reason: &str| {
            Self::sync_log(
                context,
                &book,
                trigger,
                &Tally::default(),
                sync::Outcome::Skipped,
                reason,
            );
        };
        let Some(account) = self.account.clone() else {
            return skipped(context, "signed out");
        };
        let Some(key) = sync::record_key(&book) else {
            return skipped(context, "the book's id makes no store key");
        };
        let Some(task) = self.fetch_page(context, &account.user_id, &book, 0) else {
            return Self::sync_log(
                context,
                &book,
                trigger,
                &Tally::default(),
                sync::Outcome::Failed,
                "no task slot for the list",
            );
        };
        context.store().load(key);
        self.sync = Some(SyncRun {
            book,
            user: account.user_id.clone(),
            trigger,
            record_in: false,
            record: None,
            listed: None,
            list_task: Some(task),
            entries: Vec::new(),
            stamps: BTreeMap::new(),
            expected: None,
            revision: None,
            pages: 1,
            steps: VecDeque::new(),
            in_flight: None,
            after: Record::new(&account.user_id),
            held_back: BTreeSet::new(),
            missed: Vec::new(),
            awaits: None,
            tally: Tally::default(),
            trouble: None,
        });
    }

    /// Asks for one page of `book`'s annotations, from the `start`th.
    fn fetch_page(
        &self,
        context: &mut Context,
        user: &str,
        book: &str,
        start: usize,
    ) -> Option<TaskId> {
        context.spawn(Task::Fetch {
            url: sync::page_url(&self.server, user, book, start),
            offset: 0,
            max_bytes: MAX_SYNC_LIST,
            credential: None,
            headers: self.headers(),
        })
    }

    /// Stops any sync of `book`, running or asked for, and keeps no record
    /// of it: its download is going, and a download made again must start
    /// as never synced, so nothing is taken as deleted (V1589).
    fn drop_sync(&mut self, context: &mut Context, book: &str) {
        self.sync_queue.retain(|(next, _)| next != book);
        self.held_records.retain(|(held, _, _)| held != book);
        self.baselines.remove(book);
        self.claimed.remove(book);
        self.unkept.remove(book);
        if self.sync.as_ref().is_some_and(|run| run.book == book) {
            if let Some(run) = self.sync.take() {
                let tasks = run
                    .list_task
                    .into_iter()
                    .chain(run.in_flight.map(|(t, _)| t));
                for task in tasks {
                    context.cancel(task);
                }
                Self::sync_log(
                    context,
                    &run.book,
                    run.trigger,
                    &run.tally,
                    sync::Outcome::Skipped,
                    "the download was removed",
                );
            }
            self.start_queued(context);
        }
    }

    /// Starts the syncs waiting, in order, until one is running: one that
    /// cannot start says why and does not hold up the rest.
    fn start_queued(&mut self, context: &mut Context) {
        while self.sync.is_none() {
            let Some((book, trigger)) = self.sync_queue.pop_front() else {
                break;
            };
            self.start_sync(context, book, trigger);
        }
    }

    /// Forgets the sync record of the book saved as `file`: a download made
    /// again starts as never synced, so nothing is taken as deleted.
    fn forget_sync_record(&mut self, context: &mut Context, file: &str) {
        let Some(book) = self
            .shelf
            .saved
            .iter()
            .find(|saved| saved.file == file)
            .map(|saved| saved.id.clone())
        else {
            return;
        };
        self.drop_sync(context, &book);
        if let Some(key) = sync::record_key(&book) {
            context.store().forget(key);
        }
    }

    /// The answer to loading a sync record. `false` when `key` is no sync
    /// record's.
    pub fn sync_loaded(&mut self, context: &mut Context, key: &str, result: &StoreResult) -> bool {
        if !key.starts_with(sync::RECORD_PREFIX) {
            return false;
        }
        let claimed = &self.claimed;
        let Some(run) = self
            .sync
            .as_mut()
            .filter(|run| sync::record_key(&run.book).as_deref() == Some(key))
        else {
            return true;
        };
        // A record that cannot be read is none: every mark on both sides is
        // then kept, and nothing is taken as deleted. So is one made before
        // this account took the book's memory over.
        run.record_in = true;
        run.record = match result {
            StoreResult::Loaded { value, .. } if !claimed.contains(&run.book) => value
                .as_deref()
                .and_then(|bytes| Record::decode(bytes, &run.user)),
            _ => None,
        };
        self.sync_ready(context);
        true
    }

    /// The answer to saving a sync record. `false` when `key` is no sync
    /// record's.
    pub fn sync_saved(context: &mut Context, key: &str, result: &StoreResult) -> bool {
        if !key.starts_with(sync::RECORD_PREFIX) {
            return false;
        }
        if !matches!(result, StoreResult::Saved { .. }) {
            context.log(
                LogLevel::Warn,
                format!("pharos: annotation sync record {key} not saved: {result:?}"),
            );
        }
        true
    }

    /// The marks the reader holds for `book` for `user`: the open book's as
    /// they are, or a closed one's as kept on the shelf. Why not, when not.
    fn memory_of(&self, book: &str, user: &str) -> Result<Memory, String> {
        if let Some(bytes) = self.unkept.get(book) {
            return Err(format!(
                "the book's memory of {bytes} bytes passed {} and was not kept",
                books::MAX_MEMORY
            ));
        }
        let open = self.opened && self.current.as_ref().is_some_and(|b| b.id == book);
        if open {
            if let Some(memory) = self.view.memory() {
                return Ok(memory.clone());
            }
        }
        let saved = self
            .shelf
            .get(book)
            .ok_or("the book is not on the reader")?;
        if saved.owner.is_empty() {
            return Err("the marks here are of an unknown owner".to_owned());
        }
        if !saved.marks_are(user) {
            return Err("the marks here are another account's".to_owned());
        }
        Ok(Memory::decode(saved.memory.as_bytes()))
    }

    /// Puts changed marks back: into the open book, which keeps its place,
    /// or into the shelf record of a closed one. The number of the shelf
    /// write that holds them; `None` when they could not be kept.
    fn put_memory(&mut self, context: &mut Context, book: &str, memory: Memory) -> Option<u64> {
        let encoded = String::from_utf8(memory.encode()).unwrap_or_default();
        if encoded.len() > books::MAX_MEMORY {
            return None;
        }
        let open = self.opened && self.current.as_ref().is_some_and(|b| b.id == book);
        if open && self.view.memory().is_some() {
            self.view.restore(context, memory);
            return self.keep_place(context);
        }
        let owner = self.user().to_owned();
        if self.shelf.set_memory(book, encoded, &owner) {
            self.save(context)
        } else {
            None
        }
    }

    /// What `book`'s marks are compared with: what this session last agreed,
    /// when it has synced the book, since the store may still be waiting for
    /// that record; else the record the store gave.
    fn baseline(
        &self,
        context: &mut Context,
        book: &str,
        user: &str,
        stored: Option<Record>,
    ) -> Option<Record> {
        let Some(live) = self.baselines.get(book).filter(|live| live.user == user) else {
            return stored;
        };
        if stored.as_ref() != Some(live) {
            context.log(
                LogLevel::Info,
                format!(
                    "pharos: annotation sync record book={book} outcome=compared \
                     reason=this session's record of {} marks is newer than the store's of {}",
                    live.keys.len(),
                    stored
                        .as_ref()
                        .map_or_else(|| "none".to_owned(), |r| r.keys.len().to_string())
                ),
            );
        }
        Some(live.clone())
    }

    /// Plans and starts the sync once the list and the record are both in.
    fn sync_ready(&mut self, context: &mut Context) {
        let Some(run) = self.sync.as_ref() else {
            return;
        };
        let Some(listed) = run.listed.clone().filter(|_| run.record_in) else {
            return;
        };
        let book = run.book.clone();
        let user = run.user.clone();
        let record = self.baseline(context, &book, &user, run.record.clone());
        let mut memory = match self.memory_of(&book, &user) {
            Ok(memory) => memory,
            Err(reason) => return self.sync_end(context, sync::Outcome::Skipped, &reason),
        };
        let device = sync::device_marks(&memory);
        let plan = sync::plan(&device, &listed, record.as_ref());
        let applied = sync::apply(&mut memory, &plan);
        let write = if applied.changed == 0 {
            None
        } else {
            self.put_memory(context, &book, memory)
        };
        let kept_here = applied.changed == 0 || write.is_some();
        let Some(run) = self.sync.as_mut() else {
            return;
        };
        run.awaits = write;
        run.after.pending.clone_from(&plan.owed);
        let was = |key: &str| record.as_ref().and_then(|r| r.keys.get(key)).copied();
        for mark in &plan.agreed {
            run.after
                .keys
                .insert(mark.key(), sync::fingerprint(mark.note()));
        }
        if kept_here {
            // Only what the memory took: a mark it refused is not here, and
            // the record must not say it is, or the next sync deletes it on
            // pharos.
            let mut pulled = 0;
            for mark in plan.pull.iter().chain(&plan.pull_notes) {
                if applied.refused.contains(&mark.key()) {
                    if let Some(print) = was(&mark.key()) {
                        run.after.keys.insert(mark.key(), print);
                    }
                    continue;
                }
                pulled += 1;
                run.after
                    .keys
                    .insert(mark.key(), sync::fingerprint(mark.note()));
            }
            run.tally.pulled = pulled;
            run.tally.removed_here = plan.remove_here.len();
            refuse(context, run, &plan, &applied);
        } else {
            // Not taken here: the record keeps them as they were, so the
            // next sync tries again rather than taking them as deleted.
            for mark in &plan.remove_here {
                if let Some(print) = was(&mark.key()) {
                    run.after.keys.insert(mark.key(), print);
                }
            }
            for mark in &plan.pull_notes {
                if let Some(print) = was(&mark.key()) {
                    run.after.keys.insert(mark.key(), print);
                }
            }
            run.trouble = Some(format!(
                "marks from pharos not kept: the book's memory would pass {} bytes \
                 or the book list record is not written",
                books::MAX_MEMORY
            ));
        }
        Self::queue_steps(run, &listed, &plan, record.as_ref());
        run.tally.foreign = listed.foreign();
        run.tally.refused += plan.refused;
        run.tally.conflicts = plan.conflicts;
        run.tally.kept_apart = plan.kept_apart;
        if plan.refused > 0 {
            run.trouble = Some(format!(
                "{} marks over pharos's {} per book",
                plan.refused,
                sync::SERVER_CAP
            ));
        }
        self.sync_pump(context);
    }

    /// Queues the requests of `plan` for pharos: every copy of a mark
    /// deleted here, notes changed here, marks added here.
    fn queue_steps(run: &mut SyncRun, listed: &Listed, plan: &sync::Plan, record: Option<&Record>) {
        let was = |key: &str| record.and_then(|r| r.keys.get(key)).copied();
        for held in &listed.held {
            if plan.remove_there.contains(&held.id) {
                let key = held.mark.key();
                let print = was(&key);
                // Kept until every delete lands, so a failed one is tried
                // again.
                if let Some(print) = print {
                    run.after.keys.insert(key.clone(), print);
                }
                for id in held.ids() {
                    run.steps
                        .push_back(SyncStep::Delete(id, key.clone(), print));
                }
            }
        }
        for (id, mark) in &plan.push_notes {
            // Unless the first copy holds the note already, the record
            // keeps what it had until some copy takes it.
            if let Some(print) = was(&mark.key()) {
                run.after.keys.entry(mark.key()).or_insert(print);
            }
            run.steps.push_back(SyncStep::Note(*id, mark.clone()));
        }
        run.steps
            .extend(plan.push.iter().cloned().map(SyncStep::Add));
    }

    /// Sends the next step, one at a time; ends the sync when none is left.
    fn sync_pump(&mut self, context: &mut Context) {
        let headers = self.headers();
        let server = self.server.clone();
        let Some(run) = self.sync.as_mut() else {
            return;
        };
        if run.in_flight.is_some() {
            return;
        }
        let Some(step) = run.steps.pop_front() else {
            return self.sync_end(context, sync::Outcome::Synced, "");
        };
        let (url, body) = match &step {
            SyncStep::Add(mark) => (
                sync::list_url(&server, &run.user, &run.book),
                mark.add_body(),
            ),
            SyncStep::Note(id, mark) => (
                sync::edit_url(&server, &run.user, &run.book, *id),
                sync::note_body_if(mark.note(), run.stamps.get(id).copied()),
            ),
            SyncStep::Delete(id, _, _) => (
                sync::delete_url(&server, &run.user, &run.book, *id),
                String::new(),
            ),
        };
        let task = context.spawn(Task::Post {
            url,
            body,
            content_type: "application/json".to_owned(),
            credential: None,
            headers,
            max_bytes: crate::MAX_JSON,
        });
        if let Some(task) = task {
            run.in_flight = Some((task, step));
        } else {
            run.tally.failed += 1 + run.steps.len();
            Self::hold_back(run, &step);
            for step in std::mem::take(&mut run.steps) {
                Self::hold_back(run, &step);
            }
            run.trouble = Some("no task slot for a step".to_owned());
            self.sync_end(context, sync::Outcome::Partial, "");
        }
    }

    /// A step that did not land: a delete's key stays in the record, so
    /// the copy still on pharos is deleted next time, never pulled back; a
    /// note is noted as missed by its copy.
    fn hold_back(run: &mut SyncRun, step: &SyncStep) {
        match step {
            SyncStep::Delete(_, key, print) => {
                run.held_back.insert(key.clone());
                if let Some(print) = print {
                    run.after.keys.insert(key.clone(), *print);
                }
            }
            SyncStep::Note(id, mark) => {
                run.missed
                    .push((*id, mark.key(), sync::fingerprint(mark.note())));
            }
            SyncStep::Add(_) => {}
        }
    }

    /// A page of the list came: ask for the next, or plan once it is whole.
    fn sync_page(&mut self, context: &mut Context, page: sync::Page) {
        let Some(run) = self.sync.as_mut() else {
            return;
        };
        if run.expected.is_none() {
            run.revision.clone_from(&page.revision);
        }
        let expected = *run.expected.get_or_insert(page.total);
        let revision = &run.revision;
        // The count alone misses a delete and an add between pages, which
        // moves a mark past the boundary unseen; pharos's revision does not.
        if page.revision != *revision {
            let name =
                |revision: &Option<String>| revision.clone().unwrap_or_else(|| "none".to_owned());
            let reason = format!(
                "the list changed while it was read: revision {} then {}",
                name(revision),
                name(&page.revision)
            );
            return self.sync_end(context, sync::Outcome::Failed, &reason);
        }
        if page.total != expected {
            let reason = format!(
                "the list changed while it was read: {expected} then {}",
                page.total
            );
            return self.sync_end(context, sync::Outcome::Failed, &reason);
        }
        let empty = page.entries.is_empty();
        run.entries.extend(page.entries);
        run.stamps.extend(page.stamps);
        let read = run.entries.len();
        if read >= expected {
            run.listed = Some(Listed::from_entries(&run.entries));
            run.entries = Vec::new();
            return self.sync_ready(context);
        }
        if empty {
            let reason = format!("the list ended at {read} of {expected}");
            return self.sync_end(context, sync::Outcome::Failed, &reason);
        }
        if run.pages >= sync::MAX_PAGES {
            let reason = format!("the list passed {} pages", sync::MAX_PAGES);
            return self.sync_end(context, sync::Outcome::Failed, &reason);
        }
        let (user, book) = (run.user.clone(), run.book.clone());
        let task = self.fetch_page(context, &user, &book, read);
        let Some(run) = self.sync.as_mut() else {
            return;
        };
        if let Some(task) = task {
            run.list_task = Some(task);
            run.pages += 1;
        } else {
            self.sync_end(context, sync::Outcome::Failed, "no task slot for the list");
        }
    }

    /// A task of the sync finished. `None` when it was not one.
    fn sync_task(
        &mut self,
        context: &mut Context,
        id: TaskId,
        outcome: &TaskOutcome,
    ) -> Option<Leave> {
        let run = self.sync.as_mut()?;
        if run.list_task == Some(id) {
            run.list_task = None;
            match outcome {
                TaskOutcome::Completed(bytes) => match sync::parse_page(bytes) {
                    Some(page) => self.sync_page(context, page),
                    None => self.sync_end(context, sync::Outcome::Failed, "unreadable list"),
                },
                TaskOutcome::Failed(TaskError::Unauthorized) => {
                    self.sync = None;
                    return Some(Leave::SignOut);
                }
                TaskOutcome::Failed(TaskError::Offline) => {
                    self.sync_end(context, sync::Outcome::Offline, "task error Offline");
                }
                TaskOutcome::Failed(error) => {
                    let reason = format!("list task error {error:?}");
                    self.sync_end(context, sync::Outcome::Failed, &reason);
                }
                TaskOutcome::Cancelled => {
                    self.sync_end(context, sync::Outcome::Failed, "list cancelled");
                }
            }
            return Some(Leave::Stay);
        }
        if run.in_flight.as_ref().map(|(task, _)| *task) != Some(id) {
            return None;
        }
        let Some((_, step)) = run.in_flight.take() else {
            return Some(Leave::Stay);
        };
        match (&step, outcome) {
            (SyncStep::Add(mark) | SyncStep::Note(_, mark), TaskOutcome::Completed(_)) => {
                run.after
                    .keys
                    .insert(mark.key(), sync::fingerprint(mark.note()));
                if let SyncStep::Note(id, _) = &step {
                    if let Some(owed) = run.after.pending.get_mut(&mark.key()) {
                        owed.remove(id);
                        if owed.is_empty() {
                            run.after.pending.remove(&mark.key());
                        }
                    }
                }
                run.tally.pushed += 1;
            }
            (SyncStep::Delete(_, key, _), TaskOutcome::Completed(_)) => {
                if !run.held_back.contains(key) {
                    run.after.keys.remove(key);
                }
                run.tally.removed_there += 1;
            }
            // Pharos answers 404 alike for an annotation already gone and
            // for an item this account can no longer see, and the runtime
            // gives no body to tell them apart. Taking it as gone would
            // drop the key, and the mark would come back as new when the
            // item is seen again; so the key stays, and the next list either
            // still holds the mark (the delete is sent again) or confirms it
            // is gone (the key is not carried over).
            (SyncStep::Delete(id, key, _), TaskOutcome::Failed(TaskError::NotFound)) => {
                run.tally.failed += 1;
                Self::hold_back(run, &step);
                run.trouble = Some(format!(
                    "delete of annotation {id} (mark {key}) answered not found: \
                     kept for the next list to confirm"
                ));
            }
            (_, TaskOutcome::Failed(TaskError::Unauthorized)) => {
                self.sync = None;
                return Some(Leave::SignOut);
            }
            // Pharos answers a refusal (a limit, an invalid mark) with a 4xx,
            // which the runtime reports as not found.
            (
                SyncStep::Add(mark) | SyncStep::Note(_, mark),
                TaskOutcome::Failed(TaskError::NotFound),
            ) => {
                Self::hold_back(run, &step);
                run.tally.refused += 1;
                run.trouble = Some(format!("pharos refused mark {}", mark.key()));
            }
            (_, TaskOutcome::Failed(error)) => {
                run.tally.failed += 1;
                Self::hold_back(run, &step);
                run.trouble = Some(format!("step task error {error:?}"));
                if error.worth_retrying() {
                    // The rest would fail the same way; the next sync sends them.
                    run.tally.failed += run.steps.len();
                    for step in std::mem::take(&mut run.steps) {
                        Self::hold_back(run, &step);
                    }
                }
            }
            (_, TaskOutcome::Cancelled) => {
                run.tally.failed += 1;
                Self::hold_back(run, &step);
                run.trouble = Some("step cancelled".to_owned());
            }
        }
        self.sync_pump(context);
        Some(Leave::Stay)
    }

    /// Ends the sync: keeps the record when the list was read and compared,
    /// once the marks it took here are on the shelf, logs the line, and starts the
    /// one asked for meanwhile.
    fn sync_end(&mut self, context: &mut Context, outcome: sync::Outcome, reason: &str) {
        let Some(mut run) = self.sync.take() else {
            return;
        };
        // A note some copy took is owed by the ones that missed it. One no
        // copy took leaves the record's fingerprint behind, so it is still
        // an edit made here.
        // It is owed with the note it held when it missed: a later edit
        // there ends the debt rather than being overwritten (V1589).
        for (id, key, print) in std::mem::take(&mut run.missed) {
            let held_then = run
                .listed
                .as_ref()
                .and_then(|listed| listed.held.iter().find_map(|held| held.prints.get(&id)))
                .copied();
            if let (true, Some(held_then)) = (run.after.keys.get(&key) == Some(&print), held_then) {
                run.after
                    .pending
                    .entry(key)
                    .or_default()
                    .insert(id, held_then);
            }
        }
        let listed = run.listed.is_some() && run.record_in;
        // A skipped sync compared nothing, so it has no record to give: the
        // one kept before, or waiting to be, stays. An empty one in its
        // place would bring back a mark deleted on pharos since.
        if listed && outcome == sync::Outcome::Skipped {
            context.log(
                LogLevel::Info,
                format!(
                    "pharos: annotation sync record book={} outcome=kept \
                     reason=sync skipped: {reason}",
                    run.book
                ),
            );
        } else if listed {
            self.baselines.insert(run.book.clone(), run.after.clone());
            // This record supersedes any still waiting for the book, but
            // not the shelf write that one waits for: the marks it pulled
            // are agreed now only because they are in the memory, so this
            // record waits for that write too, and is dropped if it fails.
            let pending = self
                .held_records
                .iter()
                .filter(|(book, _, _)| *book == run.book)
                .map(|(_, write, _)| *write)
                .max();
            self.held_records.retain(|(book, _, _)| *book != run.book);
            self.claimed.remove(&run.book);
            // Nor a shelf the store does not hold as it is: after a failed
            // write, the memory holds marks no write kept, and a record
            // saying they are here would have a reader started again take
            // them as deleted here, and delete them on pharos.
            let awaits = match run.awaits.max(pending).filter(|write| *write > self.landed) {
                Some(write) => Ok(Some(write)),
                None => self.write_holding_now(context),
            };
            match awaits {
                Ok(Some(write)) => {
                    self.held_records
                        .push((run.book.clone(), write, run.after.encode()));
                }
                Ok(None) => {
                    if let Some(key) = sync::record_key(&run.book) {
                        context.store().save(key, run.after.encode());
                    }
                }
                Err(()) => context.log(
                    LogLevel::Warn,
                    format!(
                        "pharos: annotation sync record book={} outcome=dropped \
                         reason=the shelf holding its marks cannot be written",
                        run.book
                    ),
                ),
            }
        }
        let (outcome, reason) = match (&run.trouble, outcome) {
            (Some(trouble), sync::Outcome::Synced) => (sync::Outcome::Partial, trouble.clone()),
            (_, sync::Outcome::Synced) => (sync::Outcome::Synced, "in step".to_owned()),
            (_, other) => (other, reason.to_owned()),
        };
        Self::sync_log(
            context,
            &run.book,
            run.trigger,
            &run.tally,
            outcome,
            &reason,
        );
        self.start_queued(context);
    }
}

/// Counts and logs the marks from pharos `run` did not take.
fn refuse(context: &mut Context, run: &mut SyncRun, plan: &sync::Plan, applied: &sync::Applied) {
    let empty: Vec<&Mark> = plan.pull.iter().filter(|m| m.is_empty_range()).collect();
    for mark in &empty {
        context.log(
            LogLevel::Warn,
            format!(
                "pharos: annotation sync mark book={} mark={} outcome=refused \
                 reason=empty range: the reader drops it when it reads the book again",
                run.book,
                mark.key()
            ),
        );
    }
    if !applied.refused.is_empty() {
        run.tally.refused += applied.refused.len();
        run.trouble = Some(format!(
            "marks from pharos not taken here: {} past what the reader holds, {} empty ranges",
            applied.refused.len() - empty.len(),
            empty.len()
        ));
    }
}

/// The question put over an open book when Pharos holds a further place.
fn place_prompt(title: &str, answer: &Answer) -> Screen {
    own(ScreenBuilder::new("pharos-book-place")
        .top_bar(title)
        .text(format!(
            "Another device reached {}%. Go there?",
            percent(answer.fraction)
        ))
        .primary_button("book-place-go", "Go")
        .button("book-place-stay", "Stay"))
}

/// A fraction as a whole percent for the prompt.
fn percent(fraction: f32) -> u32 {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let percent = (fraction.clamp(0.0, 1.0) * 100.0).round() as u32;
    percent
}

/// Records how long a step took on the main thread, for the frame log.
fn step_taken(context: &mut Context, step: &str, started: Instant, bytes: usize) {
    let ms = started.elapsed().as_millis();
    context.log(
        LogLevel::Info,
        format!("pharos: book step={step} ms={ms} bytes={bytes}"),
    );
}

/// Records why a book's bytes were not opened: its id, size and claimed
/// format, the first bytes as hex, and the reason. Never a title or a name.
fn refused(context: &mut Context, id: &str, kind: Kind, bytes: &[u8], why: &str) {
    let head = bytes.iter().take(8).fold(String::new(), |mut hex, byte| {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
        hex
    });
    context.log(
        LogLevel::Info,
        format!(
            "pharos: book open refused id={id} bytes={} kind={} head={head} why={why}",
            bytes.len(),
            kind_words(kind),
        ),
    );
}

fn own(screen: ScreenBuilder) -> Screen {
    screen.build().with_own_back(true)
}

fn kind_words(kind: Kind) -> &'static str {
    match kind {
        Kind::Epub => "an EPUB",
        Kind::Text => "text",
        Kind::Markdown => "Markdown",
        Kind::Html => "a web page",
        Kind::Pages => "a page book",
    }
}

/// What a failed request means to the person holding the reader.
fn task_words(error: TaskError) -> &'static str {
    match error {
        TaskError::Offline => "The reader is offline. Turn on Wi-Fi and try again.",
        TaskError::NotFound => "Pharos has no file for this book.",
        TaskError::TooLarge => books::TOO_BIG,
        _ => "Pharos could not be reached. Try again.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kobo_sdk::Command;
    use std::cell::Cell;

    thread_local! {
        static NOW: Cell<u64> = const { Cell::new(0) };
    }

    fn clock() -> u64 {
        NOW.with(Cell::get)
    }

    fn at(ms: u64) {
        NOW.with(|now| now.set(ms));
    }

    fn story() -> String {
        (0..400)
            .map(|n| format!("Paragraph {n} of an invented tale, with enough words in it to take up a few lines of the page and make the story long. ").repeat(3))
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// A reader with Book One, a text, open on its first page and the
    /// commands that opening sent drained.
    fn open_book() -> (Reading, Context) {
        let mut reading = Reading::new("https://p.test", "0.0");
        let mut context = Context::default();
        reading.wall = clock;
        reading.account = Some(Account {
            user_id: "u1".to_owned(),
            token: "t0k".to_owned(),
        });
        reading.loaded(&StoreResult::Loaded {
            key: books::KEY.to_owned(),
            value: None,
        });
        let text = story();
        let book = Book {
            id: "b1".to_owned(),
            title: "Book One".to_owned(),
            author: "Author A".to_owned(),
            support: Support::Reads(Kind::Text),
            kindle: false,
            image_tag: None,
            overview: String::new(),
        };
        assert!(reading.shelf.insert(Saved {
            id: "b1".to_owned(),
            file: book.file().expect("file"),
            size: text.len(),
            memory: String::new(),
            owner: String::new(),
            aside: String::new(),
        }));
        reading.current = Some(book);
        at(1_000);
        reading.read_local(&mut context, text.as_bytes());
        assert!(reading.opened, "{:?}", reading.notice);
        (reading, context)
    }

    /// The app started again and the book opened: what was kept in the
    /// record is all that is left of the last reading.
    fn restart(reading: &Reading) -> (Reading, Context, TaskId) {
        let (mut fresh, mut context) = open_book();
        let _ = spawned(&mut context);
        fresh.view.close(&mut context);
        fresh.opened = false;
        fresh.loaded(&StoreResult::Loaded {
            key: books::KEY.to_owned(),
            value: Some(reading.shelf.encode()),
        });
        fresh.read_local(&mut context, story().as_bytes());
        assert!(fresh.opened);
        let ask = ask_of(&mut context);
        (fresh, context, ask)
    }

    fn spawned(context: &mut Context) -> Vec<(TaskId, Task)> {
        context
            .take_commands()
            .into_iter()
            .filter_map(|command| match command {
                Command::Spawn { task, work } => Some((task, work)),
                _ => None,
            })
            .collect()
    }

    /// The bodies posted to Pharos's place for Book One, with the task.
    fn posts(spawned: &[(TaskId, Task)]) -> Vec<(TaskId, String)> {
        spawned
            .iter()
            .filter_map(|(id, task)| match task {
                Task::Post { url, body, .. } if url == "https://p.test/Items/b1/ReadPosition" => {
                    Some((*id, body.clone()))
                }
                _ => None,
            })
            .collect()
    }

    /// The fraction the page `number` of `count` stands for, as sent.
    #[allow(clippy::cast_precision_loss)]
    fn four_places(number: usize, count: usize) -> String {
        format!("{:.4}", (number - 1) as f32 / count as f32)
    }

    fn turn(reading: &mut Reading, pages: usize) {
        let reader = reading.view.reader_mut().expect("open");
        for _ in 0..pages {
            assert!(reader.forward());
        }
    }

    fn here(reading: &Reading) -> (String, usize, usize) {
        let reader = reading.view.reader().expect("open");
        (
            place_sync::locator(reader.memory()),
            reader.page_number(),
            reader.page_count(),
        )
    }

    #[allow(clippy::needless_pass_by_value)] // reads best with the outcome inline
    fn done(reading: &mut Reading, context: &mut Context, task: TaskId, outcome: TaskOutcome) {
        assert_eq!(reading.task(context, task, &outcome), Some(Leave::Stay));
    }

    const STORED: &str =
        r#"{"Locator":"kobo1:0:0","Fraction":0.1,"ReadAt":1,"Played":false,"Stored":true}"#;

    fn stored() -> TaskOutcome {
        TaskOutcome::Completed(STORED.as_bytes().to_vec())
    }

    #[test]
    fn a_page_turn_then_close_posts_the_place_once_and_at_close() {
        let (mut reading, mut context) = open_book();
        assert!(here(&reading).2 > 20, "the story is long");
        turn(&mut reading, 3);
        at(5_000);
        reading.keep_place(&mut context);
        let first = posts(&spawned(&mut context));
        let (locator, number, count) = here(&reading);
        assert_eq!(first.len(), 1);
        let fraction = four_places(number, count);
        let expected = format!(r#"{{"Locator":"{locator}","Fraction":{fraction},"ReadAt":5000}}"#);
        assert_eq!(first[0].1, expected);
        assert!(locator.starts_with("kobo1:"));
        // Another turn within thirty seconds is not sent...
        turn(&mut reading, 2);
        at(20_000);
        reading.keep_place(&mut context);
        assert!(posts(&spawned(&mut context)).is_empty());
        // ...but closing sends it.
        at(21_000);
        let (locator, number, count) = here(&reading);
        reading.close_book(&mut context);
        let last = posts(&spawned(&mut context));
        assert_eq!(last.len(), 1);
        assert!(last[0].1.contains(&format!("\"Locator\":\"{locator}\"")));
        assert!(last[0]
            .1
            .contains(&format!("\"Fraction\":{}", four_places(number, count))));
        // As read when that page was reached (20 s), not at the close.
        assert!(last[0].1.ends_with("\"ReadAt\":20000}"), "{}", last[0].1);
        // A later turn after thirty seconds is sent without closing.
        let (mut reading, mut context) = open_book();
        turn(&mut reading, 1);
        at(2_000);
        reading.keep_place(&mut context);
        turn(&mut reading, 1);
        at(40_000);
        reading.keep_place(&mut context);
        assert_eq!(posts(&spawned(&mut context)).len(), 2);
    }

    #[test]
    fn a_place_that_did_not_move_is_not_sent_again() {
        let (mut reading, mut context) = open_book();
        turn(&mut reading, 2);
        at(2_000);
        reading.keep_place(&mut context);
        let _ = spawned(&mut context);
        at(90_000);
        reading.close_book(&mut context);
        assert!(posts(&spawned(&mut context)).is_empty());
    }

    /// Marks pulled at open keep the book without a move: the place it
    /// opened at is not sent as a new one, over a further one elsewhere.
    #[test]
    fn a_book_kept_where_it_opened_sends_no_place() {
        let (mut reading, mut context) = open_book();
        at(2_000);
        reading.keep_place(&mut context);
        assert!(posts(&spawned(&mut context)).is_empty());
        turn(&mut reading, 1);
        at(3_000);
        reading.keep_place(&mut context);
        assert_eq!(posts(&spawned(&mut context)).len(), 1);
    }

    #[test]
    fn the_last_page_posts_the_whole_book() {
        let (mut reading, mut context) = open_book();
        while reading.view.reader_mut().expect("open").forward() {}
        assert!(!reading.view.reader().expect("open").can_go_forward());
        at(3_000);
        reading.close_book(&mut context);
        let sent = posts(&spawned(&mut context));
        assert_eq!(sent.len(), 1);
        assert!(sent[0].1.contains("\"Fraction\":1.0000"), "{}", sent[0].1);
    }

    #[test]
    fn a_send_that_failed_offline_is_kept_and_sent_again_after_the_next_call() {
        let (mut reading, mut context) = open_book();
        turn(&mut reading, 4);
        at(2_000);
        reading.close_book(&mut context);
        let sent = posts(&spawned(&mut context));
        let body = sent[0].1.clone();
        done(
            &mut reading,
            &mut context,
            sent[0].0,
            TaskOutcome::Failed(TaskError::Offline),
        );
        assert_eq!(reading.shelf.places.pending.len(), 1);
        // It is in the record the store keeps, so a restart still has it.
        let kept = Shelf::decode(&reading.shelf.encode()).expect("record");
        assert_eq!(kept.places.pending, reading.shelf.places.pending);
        // A later call that worked sends it again, the same place.
        reading.flush(&mut context);
        let again = posts(&spawned(&mut context));
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].1, body);
        done(&mut reading, &mut context, again[0].0, stored());
        assert!(reading.shelf.places.pending.is_empty());
        reading.flush(&mut context);
        assert!(posts(&spawned(&mut context)).is_empty());
    }

    #[test]
    fn the_newest_failed_place_of_a_book_replaces_the_older() {
        let (mut reading, mut context) = open_book();
        turn(&mut reading, 1);
        at(2_000);
        reading.keep_place(&mut context);
        let first = posts(&spawned(&mut context));
        done(
            &mut reading,
            &mut context,
            first[0].0,
            TaskOutcome::Failed(TaskError::Unreachable),
        );
        turn(&mut reading, 5);
        at(60_000);
        reading.keep_place(&mut context);
        let second = posts(&spawned(&mut context));
        done(
            &mut reading,
            &mut context,
            second[0].0,
            TaskOutcome::Failed(TaskError::TimedOut),
        );
        assert_eq!(reading.shelf.places.pending.len(), 1);
        assert_eq!(reading.shelf.places.pending[0].place.read_at, 60_000);
    }

    /// CR #1626 (5068571335): a place kept for one account waits for that
    /// account: another signed in on the reader sends nothing of it.
    #[test]
    fn a_place_kept_offline_is_never_sent_as_another_account() {
        let (mut reading, mut context) = open_book();
        turn(&mut reading, 4);
        at(2_000);
        reading.close_book(&mut context);
        let sent = posts(&spawned(&mut context));
        done(
            &mut reading,
            &mut context,
            sent[0].0,
            TaskOutcome::Failed(TaskError::Offline),
        );
        assert_eq!(reading.shelf.places.pending_for("u1").count(), 1);
        reading.account = Some(Account {
            user_id: "u2".to_owned(),
            token: "t2".to_owned(),
        });
        reading.flush(&mut context);
        assert!(posts(&spawned(&mut context)).is_empty(), "not u2's");
        assert_eq!(
            reading.shelf.places.pending_for("u1").count(),
            1,
            "kept for u1"
        );
        reading.account = Some(Account {
            user_id: "u1".to_owned(),
            token: "t0k".to_owned(),
        });
        reading.flush(&mut context);
        assert_eq!(posts(&spawned(&mut context)).len(), 1);
    }

    fn saved_at(reading: &Reading) -> Option<u64> {
        reading
            .shelf
            .places
            .note("u1", "b1")
            .map(|note| note.saved_at)
    }

    /// CR #1626 (5068571342): a keep with no move leaves the time of the
    /// last reading here, so a further place read elsewhere since is still
    /// newer; a move, even one too soon to send, is a newer reading.
    #[test]
    fn a_keep_without_a_move_keeps_the_last_reading_time() {
        let (mut reading, mut context) = open_book();
        at(500);
        reading.keep_place(&mut context);
        assert_eq!(saved_at(&reading), None, "kept where it opened");
        turn(&mut reading, 2);
        at(1_000);
        reading.keep_place(&mut context);
        let _ = spawned(&mut context);
        assert_eq!(saved_at(&reading), Some(1_000));
        at(10_000);
        reading.keep_place(&mut context);
        assert_eq!(saved_at(&reading), Some(1_000));
        turn(&mut reading, 1);
        at(12_000);
        reading.keep_place(&mut context);
        assert!(posts(&spawned(&mut context)).is_empty(), "too soon to send");
        assert_eq!(saved_at(&reading), Some(12_000));
        // Closing sends the move held back, and is no newer reading.
        at(20_000);
        reading.close_book(&mut context);
        assert_eq!(posts(&spawned(&mut context)).len(), 1);
        assert_eq!(saved_at(&reading), Some(12_000));
    }

    /// CR #1626 (5068571345): when the marks are too many to keep, the
    /// shelf is still written with the place to send, so a send that fails
    /// offline outlives a restart.
    #[test]
    fn a_place_to_send_is_written_when_the_marks_are_too_many() {
        let (mut reading, mut context) = open_book();
        let note = "61".repeat(3_000);
        let text =
            format!("at 0\nann 1 1 0 1 4 {note}\nann 2 2 0 2 4 {note}\nann 3 3 0 3 4 {note}\n");
        let memory = Memory::decode(text.as_bytes());
        assert!(memory.encode().len() > books::MAX_MEMORY);
        reading.view.restore(&mut context, memory);
        turn(&mut reading, 3);
        at(2_000);
        let writes = reading.writes;
        reading.close_book(&mut context);
        assert!(reading.unkept.contains_key("b1"), "the memory was refused");
        assert_eq!(reading.writes, writes + 1, "the shelf is written");
        let kept = Shelf::decode(&reading.shelf.encode()).expect("record");
        assert_eq!(kept.places.pending_for("u1").count(), 1);
    }

    /// CR #1626 (5068866717): a turn too soon after a send is kept to
    /// send, so a restart sends the newest place; only the send waits.
    #[test]
    fn a_place_too_soon_to_send_is_kept_and_sent_after_the_wait() {
        let (mut reading, mut context) = open_book();
        turn(&mut reading, 1);
        at(2_000);
        reading.keep_place(&mut context);
        let first = posts(&spawned(&mut context));
        done(
            &mut reading,
            &mut context,
            first[0].0,
            TaskOutcome::Failed(TaskError::Offline),
        );
        turn(&mut reading, 3);
        at(12_000);
        reading.keep_place(&mut context);
        assert!(posts(&spawned(&mut context)).is_empty(), "too soon");
        let kept = Shelf::decode(&reading.shelf.encode()).expect("record");
        let newest: Vec<u64> = kept
            .places
            .pending_for("u1")
            .map(|p| p.place.read_at)
            .collect();
        assert_eq!(
            newest,
            vec![12_000],
            "the newest place, ready for a restart"
        );
        at(15_000);
        reading.flush(&mut context);
        assert!(posts(&spawned(&mut context)).is_empty(), "still too soon");
        at(40_000);
        reading.flush(&mut context);
        let sent = posts(&spawned(&mut context));
        assert_eq!(sent.len(), 1);
        assert!(sent[0].1.ends_with("\"ReadAt\":12000}"), "{}", sent[0].1);
    }

    /// CR #1626 (5068866717): A sent, B too soon to send and queued, then
    /// back to A: the queue holds A again, so no flush sends stale B.
    #[test]
    fn a_turn_back_to_the_place_sent_replaces_the_one_queued() {
        let (mut reading, mut context) = open_book();
        turn(&mut reading, 1);
        at(2_000);
        reading.keep_place(&mut context);
        let first = posts(&spawned(&mut context));
        let a = first[0].1.clone();
        done(&mut reading, &mut context, first[0].0, stored());
        turn(&mut reading, 3);
        at(12_000);
        reading.keep_place(&mut context);
        assert!(posts(&spawned(&mut context)).is_empty(), "B too soon");
        assert_eq!(reading.shelf.places.pending_for("u1").count(), 1);
        let reader = reading.view.reader_mut().expect("open");
        for _ in 0..3 {
            reader.backward();
        }
        at(20_000);
        reading.keep_place(&mut context);
        let queued: Vec<_> = reading.shelf.places.pending_for("u1").cloned().collect();
        assert_eq!(queued.len(), 1);
        let locator = |body: &str| body.split('"').nth(3).map(str::to_owned);
        assert_eq!(
            Some(queued[0].place.locator.clone()),
            locator(&a),
            "A, not B"
        );
        at(40_000);
        reading.flush(&mut context);
        let sent = posts(&spawned(&mut context));
        assert_eq!(sent.len(), 1);
        assert_eq!(locator(&sent[0].1), locator(&a));
    }

    /// CR #1626 (5069124679): a place queued too soon to send and sent at
    /// a close with no turn since carries when it was reached, not the
    /// close.
    #[test]
    fn a_close_without_a_turn_sends_the_place_as_read_when_reached() {
        let (mut reading, mut context) = open_book();
        turn(&mut reading, 1);
        at(2_000);
        reading.keep_place(&mut context);
        let first = posts(&spawned(&mut context));
        done(&mut reading, &mut context, first[0].0, stored());
        turn(&mut reading, 3);
        at(12_000);
        reading.keep_place(&mut context);
        assert!(posts(&spawned(&mut context)).is_empty(), "B too soon");
        at(25_000);
        reading.close_book(&mut context);
        let sent = posts(&spawned(&mut context));
        assert_eq!(sent.len(), 1);
        assert!(sent[0].1.ends_with("\"ReadAt\":12000}"), "{}", sent[0].1);
    }

    /// CR #1626 (5069124683): a flush that sends the open book's place
    /// counts as its last send, so a move after it is neither throttled
    /// by an older send nor taken for a turn back to it.
    #[test]
    fn a_flush_of_the_open_book_counts_as_its_last_send() {
        let (mut reading, mut context) = open_book();
        turn(&mut reading, 1);
        at(2_000);
        reading.keep_place(&mut context);
        let first = posts(&spawned(&mut context));
        let a = first[0].1.clone();
        done(
            &mut reading,
            &mut context,
            first[0].0,
            TaskOutcome::Failed(TaskError::Offline),
        );
        turn(&mut reading, 3);
        at(12_000);
        reading.keep_place(&mut context);
        let _ = spawned(&mut context);
        at(40_000);
        reading.flush(&mut context);
        let flushed = posts(&spawned(&mut context));
        assert_eq!(flushed.len(), 1);
        done(&mut reading, &mut context, flushed[0].0, stored());
        assert!(reading.shelf.places.pending_for("u1").next().is_none());
        // Back to A: not where the last send (B, by flush) was, so it is
        // a move to send, not a turn back to the place sent.
        let reader = reading.view.reader_mut().expect("open");
        for _ in 0..3 {
            reader.backward();
        }
        at(45_000);
        reading.keep_place(&mut context);
        assert!(
            posts(&spawned(&mut context)).is_empty(),
            "within 30 s of the flush"
        );
        let locator = |body: &str| body.split('"').nth(3).map(str::to_owned);
        let queued: Vec<_> = reading.shelf.places.pending_for("u1").cloned().collect();
        assert_eq!(queued.len(), 1, "A is kept to send");
        assert_eq!(Some(queued[0].place.locator.clone()), locator(&a));
    }

    /// CR #1626 (5069407611): after a restart the shelf held place A (its
    /// newer memory was too big to keep) and B waited to send. A flush
    /// sends B; closing at A with no turn must not send A over it.
    #[test]
    fn a_flush_of_an_older_place_keeps_an_unmoved_close_from_sending() {
        let (mut reading, mut context) = open_book();
        let b = Place::new("kobo1:200:0".to_owned(), 0.5, 1_000);
        reading.shelf.places.queue("u1", "b1", b);
        at(40_000);
        reading.flush(&mut context);
        let flushed = posts(&spawned(&mut context));
        assert_eq!(flushed.len(), 1);
        assert!(flushed[0].1.contains("kobo1:200:0"));
        done(&mut reading, &mut context, flushed[0].0, stored());
        at(90_000);
        reading.close_book(&mut context);
        assert!(
            posts(&spawned(&mut context)).is_empty(),
            "A, unmoved, is not sent over B"
        );
    }

    /// A first reading reached B, whose send failed, and the shelf kept the
    /// book at A (its memory refused). Returns the app started again with
    /// the book open at A, B queued, B's locator and the start-up flush's
    /// send of B.
    fn restarted_at_a_with_b_queued() -> (Reading, Context, String, TaskId) {
        let (mut reading, mut context) = open_book();
        turn(&mut reading, 4);
        at(2_000);
        reading.keep_place(&mut context);
        let sent = posts(&spawned(&mut context));
        let b = sent[0].1.split('"').nth(3).expect("locator").to_owned();
        done(
            &mut reading,
            &mut context,
            sent[0].0,
            TaskOutcome::Failed(TaskError::Offline),
        );
        reading.shelf.saved[0].memory = String::new();
        let (mut fresh, mut context, ask) = restart(&reading);
        // Pharos's place for the book is not to be had: no offer.
        done(
            &mut fresh,
            &mut context,
            ask,
            TaskOutcome::Failed(TaskError::Offline),
        );
        // A context of its own: the test runtime frees no task slot, and the
        // two opens behind the restart hold some.
        let mut context = Context::default();
        assert_eq!(fresh.shelf.places.pending_for("u1").count(), 1, "B kept");
        at(40_000);
        fresh.flush(&mut context);
        let flushed = posts(&spawned(&mut context));
        assert_eq!(flushed.len(), 1);
        assert!(flushed[0].1.contains(&b), "the start-up flush sends B");
        (fresh, context, b, flushed[0].0)
    }

    /// CR #1626 (5069407611): the start-up retry of B fails; closing at A,
    /// where the book opened, with no turn sends nothing over B.
    #[test]
    fn after_a_failed_start_up_retry_an_unmoved_close_sends_nothing() {
        let (mut reading, mut context, _b, retry) = restarted_at_a_with_b_queued();
        done(
            &mut reading,
            &mut context,
            retry,
            TaskOutcome::Failed(TaskError::Offline),
        );
        at(90_000);
        reading.close_book(&mut context);
        assert!(
            posts(&spawned(&mut context)).is_empty(),
            "A, unmoved, is not sent over B"
        );
    }

    /// CR #1626 (5069407611): after the start-up flush sends B, the reader
    /// goes to B and back to A: that return is a move, and A is sent.
    #[test]
    fn a_move_to_the_flushed_place_and_back_sends_the_return() {
        let (mut reading, mut context, b, retry) = restarted_at_a_with_b_queued();
        done(&mut reading, &mut context, retry, stored());
        turn(&mut reading, 4);
        at(50_000);
        reading.keep_place(&mut context);
        assert!(posts(&spawned(&mut context)).is_empty(), "at B, which went");
        let reader = reading.view.reader_mut().expect("open");
        for _ in 0..4 {
            reader.backward();
        }
        at(60_000);
        reading.close_book(&mut context);
        let sent = posts(&spawned(&mut context));
        assert_eq!(sent.len(), 1, "back at A is sent");
        assert!(!sent[0].1.contains(&b));
    }

    /// CR #1626 (5069712063): a real move back to where the last send was
    /// is a new reading: it is kept and sent, not dropped as unchanged.
    #[test]
    fn a_move_back_to_the_place_last_sent_is_sent_again() {
        let (mut reading, mut context) = open_book();
        turn(&mut reading, 1);
        at(2_000);
        reading.keep_place(&mut context);
        let first = posts(&spawned(&mut context));
        assert_eq!(first.len(), 1);
        done(&mut reading, &mut context, first[0].0, stored());
        // On, too soon to send: kept to send later.
        turn(&mut reading, 1);
        at(10_000);
        reading.keep_place(&mut context);
        assert!(posts(&spawned(&mut context)).is_empty());
        // Back where the first send was, after the wait: a new reading.
        assert!(reading.view.reader_mut().expect("open").backward());
        at(40_000);
        reading.keep_place(&mut context);
        let back = posts(&spawned(&mut context));
        assert_eq!(back.len(), 1, "the move back is sent");
        assert!(back[0].1.ends_with("\"ReadAt\":40000}"), "{}", back[0].1);
    }

    /// CR #1626 (5069792157): after a flush sent B, a move to B too soon
    /// to send is kept, and the close with no move after it sends that
    /// reading, at the time B was reached.
    #[test]
    fn a_move_to_the_place_a_flush_sent_is_sent_at_close() {
        let (mut reading, mut context) = open_book();
        turn(&mut reading, 1);
        let b = here(&reading).0;
        assert!(reading.view.reader_mut().expect("open").backward());
        // As if a flush at 40 s sent B, read on another visit.
        reading.last_sent = Some(("b1".to_owned(), 40_000, b.clone()));
        turn(&mut reading, 1);
        at(50_000);
        reading.keep_place(&mut context);
        assert!(
            posts(&spawned(&mut context)).is_empty(),
            "too soon after the flush"
        );
        at(90_000);
        reading.close_book(&mut context);
        let sent = posts(&spawned(&mut context));
        assert_eq!(sent.len(), 1, "the close sends the move to B");
        assert!(sent[0].1.contains(&b), "{}", sent[0].1);
        assert!(sent[0].1.ends_with("\"ReadAt\":50000}"), "{}", sent[0].1);
    }

    /// CR #1626 (architecture): places to send never keep the books'
    /// memories from being written; they go first, and the drop is logged.
    #[test]
    fn places_to_send_give_way_to_the_books_in_a_full_record() {
        let (mut reading, mut context) = open_book();
        for n in 0..11 {
            assert!(reading.shelf.insert(Saved {
                id: format!("x{n}"),
                file: format!("book-x{n}.txt"),
                size: 1,
                memory: "m".repeat(16_000),
                owner: "u1".to_owned(),
                aside: String::new(),
            }));
        }
        for n in 0..64 {
            let place = Place::new(format!("kobo1:{n}:{}", "9".repeat(240)), 0.5, n);
            reading.shelf.places.queue("u1", &format!("y{n}"), place);
        }
        assert!(!reading.shelf.fits(), "the places push it over");
        let writes = reading.writes;
        let _ = context.take_commands();
        assert!(reading.save(&mut context).is_some(), "the shelf is written");
        assert_eq!(reading.writes, writes + 1);
        assert!(reading.shelf.fits());
        assert!(
            reading.shelf.places.pending.len() < 64,
            "the oldest places went"
        );
        assert!(
            reading.shelf.get("x10").is_some(),
            "every book's memory stays"
        );
        let logged = context.take_commands().into_iter().any(|c| {
            matches!(c, Command::Log { message, .. }
                if message.starts_with("pharos: book list record over its limit dropped="))
        });
        assert!(logged);
    }

    #[test]
    fn an_answer_of_refusal_or_gone_drops_the_place() {
        let (mut reading, mut context) = open_book();
        turn(&mut reading, 4);
        at(2_000);
        reading.close_book(&mut context);
        let sent = posts(&spawned(&mut context));
        // The runtime reports a 400 or a 404 alike as not found.
        done(
            &mut reading,
            &mut context,
            sent[0].0,
            TaskOutcome::Failed(TaskError::NotFound),
        );
        assert!(reading.shelf.places.pending.is_empty());
        reading.flush(&mut context);
        assert!(posts(&spawned(&mut context)).is_empty());
    }

    fn server_place(fraction: &str, read_at: u64, locator: &str) -> TaskOutcome {
        TaskOutcome::Completed(
            format!(
                "{{\"Locator\":\"{locator}\",\"Fraction\":{fraction},\"ReadAt\":{read_at},\"Played\":false,\"Stored\":true}}"
            )
            .into_bytes(),
        )
    }

    /// The ask for the place that opening the book sent.
    fn ask_of(context: &mut Context) -> TaskId {
        let fetches: Vec<TaskId> = spawned(context)
            .into_iter()
            .filter_map(|(id, task)| match task {
                Task::Fetch { url, .. } if url == "https://p.test/Items/b1/ReadPosition" => {
                    Some(id)
                }
                _ => None,
            })
            .collect();
        assert_eq!(fetches.len(), 1);
        fetches[0]
    }

    fn prompt(reading: &Reading, context: &Context) -> bool {
        format!("{:?}", reading.screen(context, &|_| None)).contains("Another device reached")
    }

    fn open_asking() -> (Reading, Context, TaskId) {
        let (reading, mut context) = open_book();
        let ask = ask_of(&mut context);
        (reading, context, ask)
    }

    #[test]
    fn a_further_place_is_offered_once_and_moves_only_after_go() {
        let (mut reading, mut context, ask) = open_asking();
        let before = here(&reading);
        done(
            &mut reading,
            &mut context,
            ask,
            server_place("0.63", 9_000, "kobo1:250:0"),
        );
        assert!(prompt(&reading, &context));
        assert!(format!("{:?}", reading.screen(&context, &|_| None)).contains("63%"));
        // Turning the page does nothing while it is asked.
        reading.action(&mut context, action_id("page-next"));
        assert_eq!(here(&reading), before);
        reading.action(&mut context, action_id("book-place-go"));
        assert!(!prompt(&reading, &context));
        let moved = reading.view.memory().expect("open").at;
        assert!(moved > 100 && moved <= 250, "moved to block {moved}");
        assert!(here(&reading).1 > 1);
        // Going is kept as a place, and told.
        assert_eq!(
            reading.shelf.get("b1").map(|saved| saved.memory.is_empty()),
            Some(false)
        );
        // The same reading is not offered again on the next open.
        reading.close_book(&mut context);
        let (mut reading, mut context, ask) = restart(&reading);
        done(
            &mut reading,
            &mut context,
            ask,
            server_place("0.63", 9_000, "kobo1:250:0"),
        );
        assert!(!prompt(&reading, &context));
    }

    #[test]
    fn staying_keeps_the_place_and_the_offer_is_not_repeated() {
        let (mut reading, mut context, ask) = open_asking();
        let before = here(&reading);
        done(
            &mut reading,
            &mut context,
            ask,
            server_place("0.63", 9_000, "kobo1:250:0"),
        );
        assert!(prompt(&reading, &context));
        reading.action(&mut context, action_id("book-place-stay"));
        assert!(!prompt(&reading, &context));
        assert_eq!(here(&reading), before);
        reading.close_book(&mut context);
        let (mut reading, mut context, ask) = restart(&reading);
        done(
            &mut reading,
            &mut context,
            ask,
            server_place("0.63", 9_000, "kobo1:250:0"),
        );
        assert!(!prompt(&reading, &context));
        // A newer reading elsewhere is offered again.
        reading.close_book(&mut context);
        let (mut reading, mut context, ask) = restart(&reading);
        done(
            &mut reading,
            &mut context,
            ask,
            server_place("0.70", 9_500, "kobo1:300:0"),
        );
        assert!(prompt(&reading, &context));
    }

    #[test]
    fn a_stranger_locator_goes_to_the_page_at_that_fraction() {
        let (mut reading, mut context, ask) = open_asking();
        let count = here(&reading).2;
        done(
            &mut reading,
            &mut context,
            ask,
            server_place("0.5", 9_000, "epubcfi(/6/4)"),
        );
        assert!(prompt(&reading, &context));
        reading.action(&mut context, action_id("book-place-go"));
        assert_eq!(here(&reading).1 - 1, count / 2);
    }

    #[test]
    fn a_nearer_older_or_missing_place_is_not_offered() {
        // Within two percent of where this reader is.
        let (mut reading, mut context, ask) = open_asking();
        done(
            &mut reading,
            &mut context,
            ask,
            server_place("0.01", 9_000, "kobo1:3:0"),
        );
        assert!(!prompt(&reading, &context));
        // Further on, but not newer than the last save here.
        let (mut reading, mut context, ask) = open_asking();
        turn(&mut reading, 1);
        at(50_000);
        reading.keep_place(&mut context);
        let _ = spawned(&mut context);
        done(
            &mut reading,
            &mut context,
            ask,
            server_place("0.9", 40_000, "kobo1:350:0"),
        );
        assert!(!prompt(&reading, &context));
        // Nothing stored (204).
        let (mut reading, mut context, ask) = open_asking();
        done(
            &mut reading,
            &mut context,
            ask,
            TaskOutcome::Completed(Vec::new()),
        );
        assert!(!prompt(&reading, &context));
        // The ask failed.
        let (mut reading, mut context, ask) = open_asking();
        done(
            &mut reading,
            &mut context,
            ask,
            TaskOutcome::Failed(TaskError::Offline),
        );
        assert!(!prompt(&reading, &context));
    }

    #[test]
    fn an_answer_for_a_book_already_closed_offers_nothing() {
        let (mut reading, mut context, ask) = open_asking();
        reading.close_book(&mut context);
        let _ = reading.task(
            &mut context,
            ask,
            &server_place("0.63", 9_000, "kobo1:250:0"),
        );
        assert!(reading.offer.is_none());
    }
}
