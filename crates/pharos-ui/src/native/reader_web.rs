//! The book reader screen (spec 023): fetches an EPUB, hands it to `quire`
//! and draws it with `quire-web` in a host the stylesheet sizes; a PDF is
//! drawn page by page on a canvas by `pdf_web.rs`. Rules (settings, size
//! cap, save timing, keys) are in `reader.rs`.
//!
//! Cost model, for TVs and headsets. Nothing animates beyond what
//! `quire-web` does for a page turn, no timer runs while reading (a save
//! is asked for on a turn, never on a clock), and leaving the screen drops
//! the view, which revokes the book's `blob:` URLs.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use dioxus::prelude::*;
use gloo_net::http::Request;
use pharos_client::api::{
    Annotation, AnnotationKind, AnnotationPlace, BookFormat, ItemRef, NativeApi, NewAnnotation,
    PharosApi as _, ReadPosition,
};
use quire::{Locator, Publication, Target};
use quire_web::{Action, Font, Selected, Settings, Start, Theme, View};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast as _;

use super::annotate::{self, note_log, Notes};
use super::app::{call, this_device, Ctx};
use super::comic_web::ComicView;
use super::kept::{resume_place, server_place_to_offer, KeptFormat};
use super::kept_web;
use super::keymap::Mode;
use super::pdf_web::PdfView;
use super::platform;
use super::reader::SearchRun;
use super::reader::{
    answered_in, check_size, flatten_toc, go_read_at, key_action, link_key, margin_label,
    offer_label, pdf_key, pdf_locator, pdf_progress, pdf_saved_index, progress_label,
    resume_target, retry_delay_ms, retryable, save_is_news, save_key, saved_fraction,
    saved_locator, size_cap, swipe_action, tap_action, too_big_message, with_answer, HostScroll,
    JumpVia, KeyAction, KeyPress, KeyTarget, PageTheme, PdfFit, PdfKey, PendingSave, PendingSaves,
    Place, ReaderSettings, SaveGate, SizeVerdict, TocRow, Typeface, LINE_HEIGHTS, MARGINS,
    OFFLINE_NOTE, PENDING_KEY, SETTINGS_KEY,
};
use super::reader::{comic_href, kept_copy_serves, version_book, version_for_format, version_href};
use super::route::Route;
use super::versions;
use super::views::{display_name, Nav};

const ROOT_ID: &str = "pharos-reader";
const HOST_ID: &str = "pharos-reader-host";

#[derive(Debug, Clone, PartialEq)]
enum Phase {
    Loading,
    Reading,
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Panel {
    Contents,
    Text,
    Notes,
}

/// The pharos theme's own colours, through the custom properties that
/// cross the shadow boundary.
fn pharos_theme() -> Theme {
    Theme {
        text: "var(--px-color-fg)".into(),
        background: "var(--px-color-bg)".into(),
        link: "var(--px-color-accent)".into(),
    }
}

fn view_settings(s: ReaderSettings) -> Settings {
    Settings {
        font_size_px: f64::from(s.font_px),
        line_height: s.line_height(),
        font: match s.typeface {
            Typeface::Book => Font::Book,
            Typeface::Serif => Font::Serif,
            Typeface::Sans => Font::Sans,
        },
        margin_px: f64::from(s.margin_px),
        theme: match s.theme {
            PageTheme::Pharos => pharos_theme(),
            PageTheme::Paper => Theme::paper(),
            PageTheme::Sepia => Theme::sepia(),
            PageTheme::Night => Theme::night(),
        },
    }
}

fn stored_settings() -> ReaderSettings {
    match platform::stored_theme(SETTINGS_KEY) {
        Ok(Some(text)) => ReaderSettings::parse(&text),
        Ok(None) => ReaderSettings::default(),
        Err(e) => {
            platform::warn(&format!("pharos: reader settings read failed error={e}"));
            ReaderSettings::default()
        }
    }
}

/// The saves still waiting for the server, read from this device.
fn load_pending() -> PendingSaves {
    match platform::stored_theme(PENDING_KEY) {
        Ok(Some(text)) => {
            let (queue, dropped) = PendingSaves::parse_counting(&text);
            if dropped > 0 {
                platform::warn(&format!(
                    "pharos: reader pending dropped {dropped} entries with no item id"
                ));
                store_pending(&queue);
            }
            queue
        }
        Ok(None) => PendingSaves::default(),
        Err(e) => {
            platform::warn(&format!("pharos: reader pending read failed error={e}"));
            PendingSaves::default()
        }
    }
}

fn store_pending(queue: &PendingSaves) {
    if let Err(e) = platform::store_theme(PENDING_KEY, &queue.to_text()) {
        platform::warn(&format!(
            "pharos: reader pending write failed queue={} error={e}",
            queue.len()
        ));
    }
}

/// Opens this reader's own place `at`. A section with no text has no
/// offset to name a page by (its locator's offset is always 0), so there
/// the place is `share` of the book, saved beside it (CR #1626).
/// `Ok(false)`: a later open took over, and this place was not shown.
async fn go_to_saved(view: &View, at: Locator, share: f64) -> Result<bool, quire_web::ViewError> {
    let mine = view.opens().wrapping_add(1);
    view.go_to(at).await?;
    if view.opens() != mine {
        // A later open (a Contents pick, a turn across sections) took over
        // while this one waited: it stands, and the share is not applied
        // over it.
        return Ok(false);
    }
    if !view.has_text() && share > 0.0 {
        // In the locator's own section: at its last page the share is its
        // end, which `go_to_fraction` would take for the next one's start.
        let mine = view.opens().wrapping_add(1);
        view.go_to_fraction_in(at.spine as usize, share).await?;
        // The same again for the open that places the share.
        if view.opens() != mine {
            return Ok(false);
        }
    }
    Ok(true)
}

/// When the reader read the page now in front of them, on this clock.
fn read_now() -> i64 {
    // Whole milliseconds are all `readAt` carries.
    #[allow(clippy::cast_possible_truncation)]
    let ms = platform::wall_clock_ms() as i64;
    ms
}

/// What the server did with a save.
enum Delivery {
    /// It answered: the position was stored, or a newer one was kept.
    Answered,
    /// The connection or the server failed; send it again later.
    Retry,
    /// The server refused it; sending it again would be refused too.
    Refused,
}

/// Sends saves, keeps those the server has not answered on this device
/// (spec 036 FR-001) and sends them again, wherever the user is in the app:
/// when the app starts, when the API comes back, when the browser goes
/// online, when the reader opens and, while any is queued, with a growing
/// wait. Nothing runs while the queue is empty. One lives for the app, in
/// context.
#[derive(Clone)]
pub(super) struct OutboxCtx(Rc<Outbox>);

struct Outbox {
    api: Signal<Option<NativeApi>>,
    /// Bumped whenever the queue changes, so what shows it redraws.
    changed: Signal<u32>,
    /// Counts [`Outbox::kick`]s so an older retry loop stops when a newer one starts.
    generation: Cell<u32>,
}

impl Outbox {
    async fn deliver(&self, id: ItemRef, save: &PendingSave) -> Delivery {
        let Some(api) = self.api.peek().clone() else {
            return Delivery::Retry;
        };
        match api
            .set_read_position(
                &call("read", "save"),
                id,
                &save.locator,
                save.fraction,
                save.read_at_ms,
            )
            .await
        {
            Ok(_) => Delivery::Answered,
            Err(e) if retryable(&e) => {
                platform::warn(&format!(
                    "pharos: reader save failed item={id} locator={} error={e}",
                    save.locator
                ));
                Delivery::Retry
            }
            Err(e) => {
                platform::warn(&format!(
                    "pharos: reader save refused item={id} locator={} error={e}",
                    save.locator
                ));
                Delivery::Refused
            }
        }
    }

    fn refresh_note(&self) {
        let mut changed = self.changed;
        let next = changed.peek().wrapping_add(1);
        changed.set(next);
    }

    /// Sends `save` now; if the server cannot be reached it is queued.
    fn submit(self: &Rc<Self>, id: ItemRef, save: PendingSave) {
        let this = self.clone();
        platform::spawn_detached(async move {
            match this.deliver(id, &save).await {
                Delivery::Answered => {
                    if !load_pending().is_empty() {
                        this.kick();
                    }
                }
                Delivery::Retry => {
                    let mut queue = load_pending();
                    queue.queue(id, save.clone());
                    store_pending(&queue);
                    platform::info(&format!(
                        "pharos: reader save queued item={id} locator={} read_at={} queue={}",
                        save.locator,
                        save.read_at_ms,
                        queue.len()
                    ));
                    this.refresh_note();
                    this.kick();
                }
                Delivery::Refused => {}
            }
        });
    }

    /// Starts sending what is queued, now, and again with a growing wait
    /// until it is empty or the reader leaves. A newer kick replaces it.
    fn kick(self: &Rc<Self>) {
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        let this = self.clone();
        platform::spawn_detached(async move {
            let mut attempt = 0;
            loop {
                if this.generation.get() != generation {
                    return;
                }
                let queue = load_pending();
                if queue.is_empty() {
                    this.refresh_note();
                    return;
                }
                for (id, save) in queue.entries() {
                    match this.deliver(id, &save).await {
                        Delivery::Retry => break,
                        Delivery::Answered | Delivery::Refused => {
                            let mut now = load_pending();
                            now.answered(id, &save);
                            store_pending(&now);
                            platform::info(&format!(
                                "pharos: reader save flushed item={id} locator={} queue={}",
                                save.locator,
                                now.len()
                            ));
                        }
                    }
                }
                this.refresh_note();
                let left = load_pending();
                if left.is_empty() {
                    return;
                }
                let wait = retry_delay_ms(attempt);
                platform::warn(&format!(
                    "pharos: reader flush waiting queue={} attempt={attempt} retry_ms={wait}",
                    left.len()
                ));
                attempt += 1;
                platform::sleep_ms(wait).await;
            }
        });
    }
}

/// A window `online` listener; removed on drop.
struct OnlineWatch(Closure<dyn FnMut(web_sys::Event)>);

impl OnlineWatch {
    fn new(mut on_online: impl FnMut() + 'static) -> Self {
        let listener = Closure::<dyn FnMut(web_sys::Event)>::new(move |_| on_online());
        if let Some(window) = web_sys::window() {
            let _ = window
                .add_event_listener_with_callback("online", listener.as_ref().unchecked_ref());
        }
        Self(listener)
    }
}

impl Drop for OnlineWatch {
    fn drop(&mut self) {
        if let Some(window) = web_sys::window() {
            let _ = window
                .remove_event_listener_with_callback("online", self.0.as_ref().unchecked_ref());
        }
    }
}

/// Called once by the app: puts the outbox in context and flushes the queue
/// when the app starts (once the API is up), when the API is replaced by a
/// reconnect and when the browser goes online.
pub(super) fn use_pending_flush(api: Signal<Option<NativeApi>>) {
    let changed = use_signal(|| 0u32);
    let outbox = use_context_provider(|| {
        OutboxCtx(Rc::new(Outbox {
            api,
            changed,
            generation: Cell::new(0),
        }))
    })
    .0;
    use_hook({
        let outbox = outbox.clone();
        move || Rc::new(OnlineWatch::new(move || outbox.kick()))
    });
    use_effect(move || {
        if api.read().is_some() && !load_pending().is_empty() {
            outbox.kick();
        }
    });
}

/// Offers the position to the server when the gate allows.
struct Saver {
    outbox: Rc<Outbox>,
    id: ItemRef,
    /// The book is kept on this device: each place is also noted in its
    /// record, for a resume with no server.
    kept: Cell<bool>,
    gate: RefCell<SaveGate>,
}

impl Saver {
    /// `read_at_ms` is when the reader reached this place, not when it is sent.
    fn send(&self, locator: &str, fraction: f32, read_at_ms: i64, forced: bool) {
        let key = save_key(locator, fraction);
        let now = platform::now_ms();
        // The kept copy's record follows every place, whatever the server
        // was last sent: a Go there notes its place there, and a turn back
        // to the page last sent must note that one again (CR #1626).
        if self.kept.get() {
            kept_web::note_position(self.id, locator, fraction, read_at_ms);
        }
        // While a save is queued the server is out of reach and a save costs
        // one local write, so the newest place is kept at every turn.
        let forced = forced || load_pending().contains(self.id);
        if !self.gate.borrow().due(&key, now, forced) {
            return;
        }
        self.gate.borrow_mut().sent(&key, now);
        platform::info(&format!(
            "pharos: reader save item={} locator={locator} fraction={fraction:.3} forced={forced}",
            self.id
        ));
        self.outbox.submit(
            self.id,
            PendingSave {
                locator: locator.to_owned(),
                fraction,
                read_at_ms,
            },
        );
    }
}

/// A book drawn one page at a time: a PDF on a canvas or a comic's pictures.
/// Every rule that reads or turns pages (keys, places, fit, progress) is the
/// same for both, so the reader holds one of these in place of either.
trait Paged {
    fn index(&self) -> usize;
    fn count(&self) -> usize;
    fn fit(&self) -> PdfFit;
    fn host_scroll(&self) -> HostScroll;
    fn scroll_by(&self, dy: f64);
    fn set_fit(&self, fit: PdfFit);
    fn turn(&self, forward: bool) -> Result<bool, String>;
    fn go_to(&self, to: usize) -> Result<bool, String>;
    fn unmount(&self);
}

macro_rules! paged_view {
    ($view:ty) => {
        impl Paged for Rc<$view> {
            fn index(&self) -> usize {
                <$view>::index(self)
            }
            fn count(&self) -> usize {
                <$view>::count(self)
            }
            fn fit(&self) -> PdfFit {
                <$view>::fit(self)
            }
            fn host_scroll(&self) -> HostScroll {
                <$view>::host_scroll(self)
            }
            fn scroll_by(&self, dy: f64) {
                <$view>::scroll_by(self, dy)
            }
            fn set_fit(&self, fit: PdfFit) {
                <$view>::set_fit(self, fit)
            }
            fn turn(&self, forward: bool) -> Result<bool, String> {
                <$view>::turn(self, forward)
            }
            fn go_to(&self, to: usize) -> Result<bool, String> {
                <$view>::go_to(self, to)
            }
            fn unmount(&self) {
                <$view>::unmount(self)
            }
        }
    };
}
paged_view!(PdfView);
paged_view!(ComicView);

/// What draws the open book: quire-web's text view or a paged view.
enum Engine {
    Epub(View),
    Pages(Box<dyn Paged>),
}

impl Engine {
    fn locator(&self) -> String {
        match self {
            Engine::Epub(view) => view.locator().to_string(),
            Engine::Pages(pdf) => pdf_locator(pdf.index()),
        }
    }

    fn progress(&self) -> f64 {
        match self {
            Engine::Epub(view) => view.progress(),
            Engine::Pages(pdf) => pdf_progress(pdf.index(), pdf.count()),
        }
    }

    /// The PDF page index (from 0) and page count; `None` for an EPUB.
    fn page(&self) -> Option<(usize, usize)> {
        match self {
            Engine::Epub(_) => None,
            Engine::Pages(pdf) => Some((pdf.index(), pdf.count())),
        }
    }

    fn unmount(&self) {
        match self {
            Engine::Epub(view) => view.unmount(),
            Engine::Pages(pdf) => pdf.unmount(),
        }
    }
}

/// An open book on screen. Holds the engine; the view's callbacks hold only
/// a `Weak` of this, so dropping the screen frees both.
struct Core {
    engine: Engine,
    saver: Saver,
    /// When the reader reached the page now shown (unix ms).
    read_at: Cell<i64>,
    /// The reader has turned a page since the book opened.
    turned: Cell<bool>,
    at_end: Cell<bool>,
    alive: Rc<Cell<bool>>,
    fraction: Signal<f64>,
    page: Signal<Option<(usize, usize)>>,
    /// Where the reader was before the last link they followed, for the
    /// Return button.
    back: Signal<Option<Locator>>,
}

impl Core {
    fn set_fraction(&self, f: f64) {
        if self.alive.get() {
            let mut shown = self.fraction;
            shown.set(f);
            let mut page = self.page;
            page.set(self.engine.page());
        }
    }

    /// The reader has gone to a new page: show how far, and offer a save.
    fn moved(&self, at_end: bool) {
        self.at_end.set(at_end);
        self.turned.set(true);
        self.read_at.set(read_now());
        self.set_fraction(if at_end { 1.0 } else { self.engine.progress() });
        self.save(false);
    }

    fn save(&self, forced: bool) {
        if !save_is_news(self.turned.get()) {
            return;
        }
        let locator = self.engine.locator();
        let fraction = saved_fraction(self.engine.progress(), self.at_end.get());
        self.saver
            .send(&locator, fraction, self.read_at.get(), forced);
    }

    async fn turn(&self, forward: bool) {
        let more = match &self.engine {
            Engine::Epub(view) => {
                let more = if forward {
                    view.next().await
                } else {
                    view.prev().await
                };
                more.map_err(|e| e.to_string())
            }
            Engine::Pages(pdf) => pdf.turn(forward),
        };
        match more {
            Ok(more) => self.moved(forward && !more),
            Err(e) => platform::warn(&format!("pharos: reader turn failed error={e}")),
        }
    }

    /// Follows a link in the book or a contents row. A link offers the way
    /// back to where it was followed from; a contents row clears it.
    async fn go(&self, target: &Target, via: JumpVia) {
        let Engine::Epub(view) = &self.engine else {
            return;
        };
        let from = view.locator();
        let (id, to, via_label) = (self.saver.id, target.encode(), via.label());
        match view.go(target).await {
            Ok(landed) => {
                platform::info(&format!(
                    "pharos: reader jump item={id} via={via_label} from={from} to={to} landed={} at={}",
                    landed.label(),
                    view.locator()
                ));
                super::report::note(&format!(
                    "reader jump via={via_label} landed={}",
                    landed.label()
                ));
                self.set_back(via.offers_return().then_some(from));
                self.moved(false);
            }
            Err(e) => {
                super::report::note(&format!("reader jump via={via_label} landed=failed"));
                platform::warn(&format!(
                    "pharos: reader jump failed item={id} via={via_label} from={from} to={to} error={e}"
                ));
            }
        }
    }

    /// Goes back to where the reader was before the last link.
    async fn go_back(&self) {
        let Engine::Epub(view) = &self.engine else {
            return;
        };
        let Some(at) = *self.back.peek() else {
            return;
        };
        let (id, from) = (self.saver.id, view.locator());
        match view.go_to(at).await {
            Ok(()) => {
                platform::info(&format!(
                    "pharos: reader jump item={id} via=return from={from} to={at} landed=place at={}",
                    view.locator()
                ));
                self.set_back(None);
                self.moved(false);
            }
            Err(e) => platform::warn(&format!(
                "pharos: reader jump failed item={id} via=return from={from} to={at} error={e}"
            )),
        }
    }

    /// Goes to a stored place (a bookmark, a highlight, a search result).
    /// An EPUB offers the way back to where the reader was.
    async fn go_place(&self, locator: &str, via: &'static str) {
        let id = self.saver.id;
        let from = self.engine.locator();
        let went = match &self.engine {
            Engine::Epub(view) => match saved_locator(locator) {
                Some(at) => view.go_to(at).await.map_err(|e| e.to_string()),
                None => Err(format!("{locator} is not an EPUB place")),
            },
            Engine::Pages(pdf) => pdf.go_to(pdf_saved_index(locator, pdf.count())).map(|_| ()),
        };
        match went {
            Ok(()) => {
                platform::info(&format!(
                    "pharos: reader jump item={id} via={via} from={from} to={locator} landed=place at={}",
                    self.engine.locator()
                ));
                if let Engine::Epub(_) = &self.engine {
                    self.set_back(from.parse().ok());
                }
                self.moved(false);
            }
            Err(e) => platform::warn(&format!(
                "pharos: reader jump failed item={id} via={via} from={from} to={locator} error={e}"
            )),
        }
    }

    fn set_back(&self, at: Option<Locator>) {
        if self.alive.get() {
            let mut back = self.back;
            back.set(at);
        }
    }

    /// Moves a kept book to the place another device read since this one
    /// noted its own, and records it as read when that device read it: the
    /// reader's Go there on the offer (FR-106). `Ok(false)`: a later open
    /// took over before it showed, so nothing is kept or answered.
    async fn adopt(&self, place: &ReadPosition) -> Result<bool, String> {
        match &self.engine {
            Engine::Epub(view) => match resume_target(&place.locator, place.fraction) {
                Some(Place::At(at, share)) => {
                    if !go_to_saved(view, at, share)
                        .await
                        .map_err(|e| e.to_string())?
                    {
                        return Ok(false);
                    }
                }
                // Another reader's kind of place (a Kobo's): its share of the book.
                Some(Place::Fraction(f)) => {
                    let mine = view.opens().wrapping_add(1);
                    view.go_to_fraction(f).await.map_err(|e| e.to_string())?;
                    // A later open took over: as `go_to_saved`.
                    if view.opens() != mine {
                        return Ok(false);
                    }
                }
                None => return Err(format!("{} is not an EPUB place", place.locator)),
            },
            Engine::Pages(pdf) => {
                pdf.go_to(pdf_saved_index(&place.locator, usize::MAX))?;
            }
        }
        // The reader closed while the move waited: nothing of it is kept,
        // or a later time would pass the stale place off as newer (CR #1626).
        if !self.alive.get() {
            return Ok(false);
        }
        // Only the reader's own Go there moves here (FR-106), so the move
        // stands even after a page turn, and is kept as newer than it.
        let read_at = go_read_at(place.read_at_ms, self.turned.get(), read_now());
        self.read_at.set(read_at);
        self.at_end.set(false);
        self.set_fraction(self.engine.progress());
        kept_web::note_position(self.saver.id, &place.locator, place.fraction, read_at);
        Ok(true)
    }

    fn apply_settings(&self, settings: ReaderSettings) {
        match &self.engine {
            Engine::Epub(view) => view.set_settings(view_settings(settings)),
            Engine::Pages(pdf) => pdf.set_fit(settings.pdf_fit),
        }
    }
}

/// What the reader needs of a book before its bytes: from the server's
/// detail, or from the record of a kept book.
struct Head {
    title: String,
    format: Option<BookFormat>,
    /// The saved place and how far through the book it is.
    saved: Option<(String, f32)>,
    /// The version (another format, V1391) to fetch; `""` is the book's own
    /// file, and a kept book is always its kept bytes.
    version: String,
}

/// The book's bytes: a kept copy first, even online (spec 036 FR-006), then
/// the network. Says where they came from for the log, and which version
/// they are. A kept copy (`kept`: the user and its format) that is gone is
/// fetched again in its own format, never as another. A failure carries the
/// version it meant to read, so the failure screen's Download asks for it.
async fn book_bytes(
    id: ItemRef,
    version: &str,
    kept: Option<(&str, BookFormat)>,
    comic: bool,
    api: Option<&NativeApi>,
    online: bool,
) -> Result<(js_sys::Uint8Array, &'static str, String), (String, String)> {
    let mut version = version.to_owned();
    if let Some((user, format)) = kept {
        match kept_web::cached_book(user, id).await {
            Some(bytes) => {
                platform::info(&format!(
                    "pharos: reader cache hit item={id} bytes={}",
                    bytes.length()
                ));
                return Ok((bytes, "cache", version));
            }
            None => platform::warn(&format!(
                "pharos: reader cache miss item={id}; the kept copy is gone"
            )),
        }
        let (Some(api), true) = (api, online) else {
            return Err((
                "This book is not on this device and there is no connection.".into(),
                version,
            ));
        };
        let d = api
            .detail(&call("read", "refetch"), id)
            .await
            .map_err(|e| {
                (
                    format!("The book could not be loaded: {e}"),
                    version.clone(),
                )
            })?;
        let found = d
            .book
            .as_ref()
            .and_then(|b| version_for_format(b, &d.versions, format));
        let Some(found) = found else {
            platform::warn(&format!(
                "pharos: reader failed item={id} kept={format:?} error=no version in the kept format"
            ));
            return Err((
                "This book is no longer offered in the format kept here.".into(),
                version,
            ));
        };
        platform::info(&format!(
            "pharos: reader refetching kept copy item={id} kept={format:?} version={}",
            if found.is_empty() {
                "primary"
            } else {
                found.as_str()
            }
        ));
        version = found;
    }
    if !online {
        return Err((
            "This book is not on this device and there is no connection.".into(),
            version,
        ));
    }
    match fetch_book(id, &version, comic).await {
        Ok(bytes) => Ok((bytes, "network", version)),
        Err(message) => Err((message, version)),
    }
}

/// What follows a book opening, off the critical path (FR-008). A kept
/// book notes the open and why it is kept now; a book fetched for reading
/// and not kept is written to the cache from the bytes already in hand,
/// when a policy keeps it. Then the books the settings no longer keep go.
fn after_open(
    id: ItemRef,
    title: String,
    format: KeptFormat,
    api: Option<NativeApi>,
    core: Rc<Core>,
    fetched: Option<js_sys::Uint8Array>,
) {
    platform::spawn_detached(async move {
        if core.saver.kept.get() {
            kept_web::note_open(id);
        } else if let (Some(bytes), Some(api)) = (fetched, api) {
            let place = (core.engine.locator(), core.engine.progress() as f32);
            match kept_web::within(
                kept_web::SERVER_CHECK_MS,
                api.me(&call("read", "auto-keep")),
            )
            .await
            {
                Some(Ok(me)) => {
                    if kept_web::auto_keep(id, &title, format, &me.id, &bytes, place).await {
                        core.saver.kept.set(true);
                    }
                }
                Some(Err(e)) => platform::warn(&format!(
                    "pharos: kept auto skipped item={id} why=could not tell who is signed in: {e}"
                )),
                None => platform::warn(&format!(
                    "pharos: kept auto skipped item={id} why=no answer in {} ms",
                    kept_web::SERVER_CHECK_MS
                )),
            }
        }
        kept_web::enforce("open").await;
    });
}

/// Once a kept book is open, asks the server who is signed in, for at most
/// [`kept_web::SERVER_CHECK_MS`], and closes the book if the copy was kept
/// by someone else (FR-005). Never delays the book: a dead connection that
/// still reports online (a tunnel) just leaves it open.
/// Once a kept book is open, asks the server for its place, for at most
/// [`kept_web::SERVER_CHECK_MS`], and moves to it when another device read
/// further since this one did (spec 036 US4). Never delays the book.
fn check_place_later(
    id: ItemRef,
    api: Signal<Option<NativeApi>>,
    alive: Rc<Cell<bool>>,
    core: Rc<RefCell<Option<Rc<Core>>>>,
    mut offer: Signal<Option<ReadPosition>>,
) {
    platform::spawn_detached(async move {
        let Some(api) = api.peek().clone() else {
            return;
        };
        if kept_web::is_offline() {
            return;
        }
        let asked = kept_web::within(
            kept_web::SERVER_CHECK_MS,
            api.detail(&call("read", "place"), id),
        )
        .await;
        let detail = match asked {
            Some(Ok(d)) => d,
            Some(Err(e)) => {
                platform::warn(&format!(
                    "pharos: reader could not fetch the server place item={id} error={e}"
                ));
                return;
            }
            None => {
                platform::warn(&format!(
                    "pharos: reader could not fetch the server place item={id} error=no answer in {} ms",
                    kept_web::SERVER_CHECK_MS
                ));
                return;
            }
        };
        let held = core.borrow().clone();
        let (true, Some(c), Some(store)) = (alive.get(), held, kept_web::read()) else {
            return;
        };
        let Some(book) = store.find(&id.to_string()) else {
            return;
        };
        let queued = load_pending()
            .entries()
            .into_iter()
            .find(|(queued, _)| *queued == id)
            .map(|(_, save)| save);
        let Some(place) = server_place_to_offer(
            book,
            queued.as_ref(),
            detail.read_position.as_ref(),
            c.turned.get(),
            answered_offer(&store.user, id),
        ) else {
            return;
        };
        // Never moved without asking (spec 051 FR-106): the reader chooses.
        platform::info(&format!(
            "pharos: reader offered the server place item={id} at={} fraction={:.3} read_at={}",
            place.locator, place.fraction, place.read_at_ms
        ));
        offer.set(Some(place.clone()));
    });
}

/// Where the readings already offered and answered are kept, one
/// `user/id=read_at_ms` line per account and book, so each is offered once.
const OFFERS_KEY: &str = "pharos.reader.offers";

/// The reading `user` last answered in book `id` (Go or Stay).
fn answered_offer(user: &str, id: ItemRef) -> Option<i64> {
    let text = platform::stored_theme(OFFERS_KEY).ok().flatten()?;
    answered_in(&text, user, &id.to_string())
}

/// The account a kept book's offer is answered for: the one that kept it.
fn offer_user() -> String {
    kept_web::read().map(|store| store.user).unwrap_or_default()
}

/// Notes that `user` answered the offer of `place` in book `id`, and how,
/// for the log. Keeps the 50 latest.
fn answer_offer(user: &str, id: ItemRef, place: &ReadPosition, went: bool) {
    let text = platform::stored_theme(OFFERS_KEY)
        .ok()
        .flatten()
        .unwrap_or_default();
    let kept = with_answer(&text, user, &id.to_string(), place.read_at_ms, 50);
    if let Err(e) = platform::store_theme(OFFERS_KEY, &kept) {
        platform::warn(&format!(
            "pharos: reader offer answer not kept item={id} error={e}"
        ));
    }
    platform::info(&format!(
        "pharos: reader offer answered item={id} went={went} fraction={:.3} read_at={}",
        place.fraction, place.read_at_ms
    ));
}

fn check_user_later(
    user: String,
    id: ItemRef,
    api: Signal<Option<NativeApi>>,
    alive: Rc<Cell<bool>>,
    core: Rc<RefCell<Option<Rc<Core>>>>,
    mut phase: Signal<Phase>,
) {
    platform::spawn_detached(async move {
        // The connection may only come up after the book is open.
        let Some(api) = api.peek().clone() else {
            return;
        };
        if kept_web::is_offline() {
            return;
        }
        let asked = kept_web::within(kept_web::SERVER_CHECK_MS, api.me(&call("read", "me"))).await;
        let me = match asked {
            Some(Ok(me)) => me,
            Some(Err(e)) => {
                platform::warn(&format!(
                    "pharos: reader could not confirm the user item={id} error={e}"
                ));
                return;
            }
            None => {
                platform::warn(&format!(
                    "pharos: reader could not confirm the user item={id} error=no answer in {} ms",
                    kept_web::SERVER_CHECK_MS
                ));
                return;
            }
        };
        if me.id == user || !alive.get() || !kept_web::reconcile(&me.id) {
            return;
        }
        platform::warn(&format!(
            "pharos: reader closes kept copy item={id} reason=another user"
        ));
        let held = core.borrow_mut().take();
        if let Some(c) = held {
            c.engine.unmount();
        }
        phase.set(Phase::Failed(
            "This book was kept by another account and has been removed from this device.".into(),
        ));
    });
}

struct Opened {
    core: Rc<Core>,
    toc: Vec<TocRow>,
}

/// Aborts the request when dropped, so leaving the screen mid-download (the
/// future is dropped with it) stops the transfer.
struct AbortOnDrop(web_sys::AbortController);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The book's bytes as the browser holds them, refused before the body is
/// read when a weak device would hold too many of them. A PDF goes to its
/// module from here without a copy through this module's memory.
async fn fetch_book(id: ItemRef, version: &str, comic: bool) -> Result<js_sys::Uint8Array, String> {
    let cap = size_cap(this_device(), &platform::user_agent());
    let controller = AbortOnDrop(web_sys::AbortController::new().map_err(|e| format!("{e:?}"))?);
    let href = if comic {
        comic_href(id, version)
    } else {
        version_href(id, version)
    };
    let response = Request::get(&href)
        .abort_signal(Some(&controller.0.signal()))
        .send()
        .await
        .map_err(|e| format!("The download failed: {e}"))?;
    if !response.ok() {
        // A comic the server cannot read (a CBR) answers 422 with the reason
        // in plain text; that is the line to show.
        if response.status() == 422 {
            if let Some(reason) = response
                .text()
                .await
                .ok()
                .map(|t| t.trim().chars().take(200).collect::<String>())
                .filter(|t| !t.is_empty())
            {
                platform::warn(&format!(
                    "pharos: reader refused by the server item={id} status=422 reason={reason}"
                ));
                return Err(reason);
            }
        }
        return Err(format!(
            "The server answered {} {}.",
            response.status(),
            response.status_text()
        ));
    }
    let length = response
        .headers()
        .get("content-length")
        .and_then(|v| v.trim().parse::<u64>().ok());
    match check_size(length, cap) {
        SizeVerdict::Open => {}
        SizeVerdict::OpenUnknown => platform::warn(&format!(
            "pharos: reader size unknown item={id} (no Content-Length); opening"
        )),
        SizeVerdict::TooBig { bytes, cap } => {
            platform::warn(&format!(
                "pharos: reader refused item={id} bytes={bytes} cap={cap}"
            ));
            return Err(too_big_message(bytes, cap));
        }
    }
    let failed = |e: wasm_bindgen::JsValue| format!("The download failed: {e:?}");
    let raw: web_sys::Response = response.into();
    let promise = raw.array_buffer().map_err(failed)?;
    let buffer = wasm_bindgen_futures::JsFuture::from(promise)
        .await
        .map_err(failed)?;
    Ok(js_sys::Uint8Array::new(&buffer))
}

#[allow(clippy::too_many_arguments)]
async fn open_book(
    outbox: Rc<Outbox>,
    kept: bool,
    id: ItemRef,
    saved: Option<Place>,
    settings: ReaderSettings,
    fraction: Signal<f64>,
    page: Signal<Option<(usize, usize)>>,
    back: Signal<Option<Locator>>,
    alive: Rc<Cell<bool>>,
    bytes: Vec<u8>,
    on_action: impl Fn(Action) + 'static,
) -> Result<Opened, String> {
    let book =
        Publication::open_epub(bytes).map_err(|e| format!("The book cannot be read: {e}"))?;
    let toc = flatten_toc(book.toc());
    let host = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(HOST_ID))
        .ok_or("The reader has no page to draw on.")?;
    let view = View::mount(&host, Rc::new(book), view_settings(settings))
        .map_err(|e| format!("The reader could not start: {e}"))?;
    view.on_action(on_action);
    let opened = match saved {
        Some(Place::Fraction(f)) => {
            platform::info(&format!(
                "pharos: reader opened another reader's place item={id} fraction={f:.3}"
            ));
            match view.go_to_fraction(f).await {
                Ok(()) => Ok(()),
                Err(_) => view.open(0, Start::Beginning).await,
            }
        }
        Some(Place::At(at, share)) => match go_to_saved(&view, at, share).await {
            // Superseded or shown, the book is open.
            Ok(_) => Ok(()),
            // A book replaced by one with fewer sections leaves a place that
            // is not in it; open at the start rather than never.
            Err(e) => {
                platform::warn(&format!(
                    "pharos: reader saved place unusable item={id} locator={at} error={e}; opening at the start"
                ));
                view.open(0, Start::Beginning).await
            }
        },
        None => view.open(0, Start::Beginning).await,
    };
    if let Err(e) = opened {
        view.unmount();
        return Err(format!("The book cannot be shown: {e}"));
    }
    let core = Rc::new(Core {
        engine: Engine::Epub(view),
        saver: Saver {
            outbox,
            id,
            kept: Cell::new(kept),
            gate: RefCell::new(SaveGate::default()),
        },
        read_at: Cell::new(read_now()),
        turned: Cell::new(false),
        at_end: Cell::new(false),
        alive,
        fraction,
        page,
        back,
    });
    core.set_fraction(core.engine.progress());
    Ok(Opened { core, toc })
}

/// Opens a PDF, or a comic's pictures, on the page `saved` names, if any.
#[allow(clippy::too_many_arguments)]
async fn open_pdf(
    outbox: Rc<Outbox>,
    kept: bool,
    id: ItemRef,
    saved: Option<&str>,
    settings: ReaderSettings,
    fraction: Signal<f64>,
    page: Signal<Option<(usize, usize)>>,
    back: Signal<Option<Locator>>,
    alive: Rc<Cell<bool>>,
    bytes: &js_sys::Uint8Array,
    comic: bool,
    on_broken: Box<dyn Fn(String)>,
) -> Result<Opened, String> {
    let host = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(HOST_ID))
        .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok())
        .ok_or("The reader has no page to draw on.")?;
    // The count is only known once the file is open, so a saved page is held
    // inside the book by the view.
    let wanted = saved.map_or(0, |text| pdf_saved_index(text, usize::MAX));
    let view: Box<dyn Paged> = if comic {
        Box::new(ComicView::open(host, bytes, wanted, settings.pdf_fit, id)?)
    } else {
        Box::new(PdfView::open(host, bytes, wanted, settings.pdf_fit, id, on_broken).await?)
    };
    let core = Rc::new(Core {
        engine: Engine::Pages(view),
        saver: Saver {
            outbox,
            id,
            kept: Cell::new(kept),
            gate: RefCell::new(SaveGate::default()),
        },
        read_at: Cell::new(read_now()),
        turned: Cell::new(false),
        at_end: Cell::new(false),
        alive,
        fraction,
        page,
        back,
    });
    core.set_fraction(core.engine.progress());
    Ok(Opened {
        core,
        toc: Vec::new(),
    })
}

/// A page-wide `keydown` listener that reports the press and what it came
/// from; a taken press is not the browser's too. Removed on drop.
struct KeyWatch(Closure<dyn FnMut(web_sys::KeyboardEvent)>);

impl KeyWatch {
    fn new(mut on_press: impl FnMut(KeyPress<'_>) -> bool + 'static) -> Self {
        let listener =
            Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(move |e: web_sys::KeyboardEvent| {
                let target = e
                    .target()
                    .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
                    .map_or(KeyTarget::Page, |el| {
                        if el
                            .closest("input, select, textarea")
                            .ok()
                            .flatten()
                            .is_some()
                        {
                            KeyTarget::Field
                        } else if el.closest("button, a").ok().flatten().is_some() {
                            KeyTarget::Control
                        } else {
                            KeyTarget::Page
                        }
                    });
                let key = e.key();
                let press = KeyPress {
                    key: &key,
                    ctrl: e.ctrl_key(),
                    meta: e.meta_key(),
                    alt: e.alt_key(),
                    shift: e.shift_key(),
                    target,
                };
                if on_press(press) {
                    e.prevent_default();
                }
            });
        if let Some(window) = web_sys::window() {
            let _ = window
                .add_event_listener_with_callback("keydown", listener.as_ref().unchecked_ref());
        }
        Self(listener)
    }
}

impl Drop for KeyWatch {
    fn drop(&mut self) {
        if let Some(window) = web_sys::window() {
            let _ = window
                .remove_event_listener_with_callback("keydown", self.0.as_ref().unchecked_ref());
        }
    }
}

fn leave(nav: Nav, id: ItemRef) {
    if !platform::go_back() {
        nav.0.call(Route::Title(id));
    }
}

fn flush(core: &RefCell<Option<Rc<Core>>>) {
    let held = core.borrow().clone();
    if let Some(c) = held {
        c.save(true);
    }
}

/// A note being written: on a new highlight (`selected`) or on a stored
/// annotation (`editing`).
#[derive(Debug, Clone, PartialEq)]
struct Draft {
    /// The account the note is being written as; a draft is shown and saved
    /// only while that account is the one signed in (V1587).
    owner: Option<annotate::CacheScope>,
    editing: Option<u64>,
    selected: Option<Selected>,
    text: String,
}

/// The highlighted ranges of `list` that an EPUB can mark.
fn mark_ranges(list: &[Annotation]) -> Vec<(Locator, Locator)> {
    list.iter()
        .filter(|a| a.kind != AnnotationKind::Bookmark)
        .filter_map(|a| match annotate::spot(a) {
            annotate::Spot::Text(from) => Some((from, saved_locator(&a.end_locator)?)),
            _ => None,
        })
        .collect()
}

/// A document `selectionchange` listener; removed on drop.
struct SelectionWatch(Closure<dyn FnMut(web_sys::Event)>);

impl SelectionWatch {
    fn new(mut on_change: impl FnMut() + 'static) -> Self {
        let listener = Closure::<dyn FnMut(web_sys::Event)>::new(move |_| on_change());
        if let Some(document) = web_sys::window().and_then(|w| w.document()) {
            let _ = document.add_event_listener_with_callback(
                "selectionchange",
                listener.as_ref().unchecked_ref(),
            );
        }
        Self(listener)
    }
}

impl Drop for SelectionWatch {
    fn drop(&mut self) {
        if let Some(document) = web_sys::window().and_then(|w| w.document()) {
            let _ = document.remove_event_listener_with_callback(
                "selectionchange",
                self.0.as_ref().unchecked_ref(),
            );
        }
    }
}

fn clear_selection() {
    if let Some(selection) = web_sys::window().and_then(|w| w.get_selection().ok().flatten()) {
        let _ = selection.remove_all_ranges();
    }
}

/// `/read/{id}`: the book, full screen.
#[component]
pub fn ReaderScreen(id: ItemRef) -> Element {
    let ctx = use_context::<Ctx>();
    let nav = use_context::<Nav>();
    super::keys::use_key_mode(Mode::Reader);
    super::root_data::use_root_flag(super::root_data::READER);
    let mut phase = use_signal(|| Phase::Loading);
    let mut title = use_signal(String::new);
    let mut toc = use_signal(Vec::<TocRow>::new);
    let fraction = use_signal(|| 0.0f64);
    let page = use_signal(|| None::<(usize, usize)>);
    let back = use_signal(|| None::<Locator>);
    // Another device's further place, offered once (spec 051 FR-106).
    let offer = use_signal(|| None::<ReadPosition>);
    // The last Go there failed: the offer stays, with a line saying so.
    let offer_failed = use_signal(|| false);
    let mut is_pdf = use_signal(|| false);
    let mut book_version = use_signal(String::new);
    let swipe_from = use_hook(|| Rc::new(Cell::new(f64::NAN)));
    let swiped = use_hook(|| Rc::new(Cell::new(false)));
    let mut settings = use_signal(stored_settings);
    let mut panel = use_signal(|| None::<Panel>);
    let alive = use_hook(|| Rc::new(Cell::new(true)));
    let core = use_hook(|| Rc::new(RefCell::new(None::<Rc<Core>>)));
    let started = use_hook(|| Rc::new(Cell::new(false)));
    let outbox = use_context::<OutboxCtx>().0;
    let notes = use_hook(|| {
        Notes::new(
            id,
            &ctx,
            "read",
            annotate::READER_CACHE_KEY,
            kept_web::is_offline,
        )
    });
    let selection = use_signal(|| None::<Selected>);
    let mut draft = use_signal(|| None::<Draft>);
    let mut query = use_signal(String::new);
    let mut hits = use_signal(Vec::<(Locator, String)>::new);
    let mut search_line = use_signal(|| None::<String>);
    let search_run = use_hook(|| Rc::new(SearchRun::default()));

    // The list comes from the server once the connection is up; until then
    // (and with none) the device's copy shows.
    // A change of account drops the list for the new one's (V1587).
    use_effect(move || {
        let connected = ctx.api.read().is_some();
        let now = notes.own();
        // A note half written as another account goes with that account.
        let kept = draft
            .peek()
            .as_ref()
            .is_none_or(|d| annotate::owned_by(d.owner.as_ref(), now.as_ref()));
        if !kept {
            platform::info(&format!(
                "pharos: annotation draft item={id:?} verdict=dropped reason=account_changed"
            ));
            draft.set(None);
        }
        if connected {
            notes.load();
        }
    });

    // Highlights are drawn on the page once the book is open, and again
    // whenever the list changes.
    use_effect({
        let core = core.clone();
        move || {
            let ranges = mark_ranges(&notes.shown());
            if *phase.read() != Phase::Reading {
                return;
            }
            let held = core.borrow().clone();
            if let Some(Engine::Epub(view)) = held.as_ref().map(|c| &c.engine) {
                let count = ranges.len();
                let drawn = view.set_marks(ranges);
                platform::info(&format!(
                    "pharos: reader marks item={id} count={count} drawn={drawn}"
                ));
            }
        }
    });

    // Opening the book is a chance to send what was queued.
    use_effect({
        let outbox = outbox.clone();
        move || {
            if ctx.api.read().is_some() && !load_pending().is_empty() {
                outbox.kick();
            }
        }
    });

    use_effect({
        let (alive, core, started, outbox) =
            (alive.clone(), core.clone(), started.clone(), outbox.clone());
        move || {
            let api = ctx.api.read().clone();
            let held = kept_web::read().and_then(|store| {
                let book = store.find(&id.to_string())?.clone();
                Some((store.user.clone(), book))
            });
            // A kept book opens from the device without waiting for the
            // server; any other needs the connection.
            if api.is_none() && held.is_none() {
                return;
            }
            if started.replace(true) {
                return;
            }
            let (alive, core, outbox) = (alive.clone(), core.clone(), outbox.clone());
            let live_api = ctx.api;
            spawn(async move {
                let began = platform::now_ms();
                // The format picked on the title page (V1391).
                let stored = platform::stored_theme(&versions::version_key(id))
                    .ok()
                    .flatten();
                let mut held = held;
                let mut detail = None;
                // A kept copy opens first unless the title page picked a
                // version of another format: that one is fetched instead.
                if let (Some((_, book)), Some(api), Some(pick)) =
                    (&held, &api, stored.as_deref().filter(|p| !p.is_empty()))
                {
                    if !kept_web::is_offline() {
                        // Bounded: a slow server must not hold up a book
                        // this device already has.
                        let checked = kept_web::within(
                            kept_web::SERVER_CHECK_MS,
                            api.detail(&call("read", "load"), id),
                        )
                        .await;
                        match checked {
                            None => platform::warn(&format!(
                                "pharos: reader kept copy used item={id} why=no answer on the picked format in {} ms",
                                kept_web::SERVER_CHECK_MS
                            )),
                            Some(Ok(d)) => {
                                let kept = book.format.book_format();
                                let passed_over = d.book.as_ref().is_some_and(|b| {
                                    !kept_copy_serves(kept, b, &d.versions, pick)
                                });
                                if passed_over {
                                    platform::info(&format!(
                                        "pharos: reader skipped kept copy item={id} kept={} picked={pick}",
                                        book.format.label()
                                    ));
                                    held = None;
                                    detail = Some(d);
                                }
                            }
                            Some(Err(e)) => platform::warn(&format!(
                                "pharos: reader kept copy used item={id} why=could not check the picked format: {e}"
                            )),
                        }
                    }
                }
                let head = match (&held, &api) {
                    (Some((_, book)), _) => {
                        let queued = load_pending()
                            .entries()
                            .into_iter()
                            .find(|(queued, _)| *queued == id)
                            .map(|(_, save)| save);
                        Head {
                            title: book.title.clone(),
                            format: Some(book.format.book_format()),
                            saved: resume_place(book, queued.as_ref()),
                            version: String::new(),
                        }
                    }
                    (None, Some(api)) => {
                        let looked_up = match detail.take() {
                            Some(d) => Ok(d),
                            None => api.detail(&call("read", "load"), id).await,
                        };
                        match looked_up {
                            Ok(d) => {
                                let version =
                                    versions::chosen_version(&d.versions, stored.as_deref())
                                        .to_owned();
                                Head {
                                    title: display_name(&d.item),
                                    format: d
                                        .book
                                        .as_ref()
                                        .map(|b| version_book(b, &d.versions, &version).format),
                                    saved: d
                                        .read_position
                                        .as_ref()
                                        .map(|p| (p.locator.clone(), p.fraction)),
                                    version,
                                }
                            }
                            Err(e) => {
                                platform::warn(&format!(
                                    "pharos: reader failed item={id} error={e}"
                                ));
                                phase.set(Phase::Failed(format!(
                                    "The book could not be loaded: {e}"
                                )));
                                return;
                            }
                        }
                    }
                    (None, None) => return,
                };
                title.set(head.title.clone());
                book_version.set(head.version.clone());
                let version_log = match head.version.as_str() {
                    "" => "primary".to_owned(),
                    v => v.to_owned(),
                };
                let format = head.format;
                if !matches!(
                    format,
                    Some(BookFormat::Epub | BookFormat::Pdf | BookFormat::Comic)
                ) {
                    platform::warn(&format!(
                        "pharos: reader failed item={id} format={format:?} error=not an EPUB, PDF or comic"
                    ));
                    phase.set(Phase::Failed("This book cannot be opened here.".into()));
                    return;
                }
                let kept_user = held.as_ref().map(|(user, _)| user.clone());
                let kept = kept_user.is_some();
                let online = api.is_some() && !kept_web::is_offline();
                if let Some(user) = kept_user.clone() {
                    check_user_later(user, id, live_api, alive.clone(), core.clone(), phase);
                }
                if matches!(format, Some(BookFormat::Pdf | BookFormat::Comic)) {
                    let comic = format == Some(BookFormat::Comic);
                    is_pdf.set(true);
                    let (bytes, from, fetched) = match book_bytes(
                        id,
                        &head.version,
                        kept_user.as_deref().zip(format),
                        comic,
                        api.as_ref(),
                        online,
                    )
                    .await
                    {
                        Ok(b) => b,
                        Err((message, meant)) => {
                            book_version.set(meant);
                            platform::warn(&format!(
                                "pharos: reader failed item={id} error={message}"
                            ));
                            phase.set(Phase::Failed(message));
                            return;
                        }
                    };
                    book_version.set(fetched);
                    let length = bytes.length();
                    let auto = (!kept && from == "network" && kept_web::wants_auto())
                        .then(|| bytes.clone());
                    let saved = head.saved.as_ref().map(|(locator, _)| locator.clone());
                    let opened = open_pdf(
                        outbox,
                        kept,
                        id,
                        saved.as_deref(),
                        *settings.peek(),
                        fraction,
                        page,
                        back,
                        alive.clone(),
                        &bytes,
                        comic,
                        // The module trapped: say so, with the download, and
                        // let the next open start a fresh module.
                        Box::new({
                            let alive = alive.clone();
                            move |message| {
                                if alive.get() {
                                    platform::warn(&format!(
                                        "pharos: reader failed item={id} error={message}"
                                    ));
                                    let mut phase = phase;
                                    phase.set(Phase::Failed(message));
                                }
                            }
                        }),
                    )
                    .await;
                    match opened {
                        Ok(o) if alive.get() => {
                            let at = o.core.engine.locator();
                            let opened_core = o.core.clone();
                            *core.borrow_mut() = Some(o.core);
                            phase.set(Phase::Reading);
                            if kept {
                                check_place_later(id, live_api, alive.clone(), core.clone(), offer);
                            }
                            after_open(
                                id,
                                head.title.clone(),
                                if comic {
                                    KeptFormat::Comic
                                } else {
                                    KeptFormat::Pdf
                                },
                                api.clone(),
                                opened_core,
                                auto,
                            );
                            platform::info(&format!(
                                "pharos: reader opened item={id} format={} from={from} bytes={length} ms={:.0} resumed={} at={} version={}",
                                if comic { "comic" } else { "pdf" },
                                platform::now_ms() - began,
                                saved.is_some(),
                                at,
                                version_log
                            ));
                        }
                        Ok(o) => o.core.engine.unmount(),
                        Err(message) => {
                            platform::warn(&format!(
                                "pharos: reader failed item={id} bytes={length} error={message}"
                            ));
                            phase.set(Phase::Failed(message));
                        }
                    }
                    return;
                }
                let (bytes, from, fetched) = match book_bytes(
                    id,
                    &head.version,
                    kept_user.as_deref().zip(format),
                    false,
                    api.as_ref(),
                    online,
                )
                .await
                {
                    Ok(b) => b,
                    Err((message, meant)) => {
                        book_version.set(meant);
                        platform::warn(&format!("pharos: reader failed item={id} error={message}"));
                        phase.set(Phase::Failed(message));
                        return;
                    }
                };
                book_version.set(fetched);
                let auto =
                    (!kept && from == "network" && kept_web::wants_auto()).then(|| bytes.clone());
                let bytes = js_sys::Uint8Array::to_vec(&bytes);
                let length = bytes.len();
                let saved = head
                    .saved
                    .as_ref()
                    .and_then(|(locator, fraction)| resume_target(locator, *fraction));
                // The view calls back from outside the runtime; it holds the
                // core weakly so the two cannot keep each other alive.
                let weak = Rc::new(RefCell::new(std::rc::Weak::<Core>::new()));
                let handler = {
                    let weak = weak.clone();
                    move |action: Action| {
                        let Some(c) = weak.borrow().upgrade() else {
                            return;
                        };
                        match action {
                            Action::Next => platform::spawn_detached(async move {
                                c.turn(true).await;
                            }),
                            Action::Prev => platform::spawn_detached(async move {
                                c.turn(false).await;
                            }),
                            Action::Jump(target) => platform::spawn_detached(async move {
                                c.go(&target, JumpVia::Link).await;
                            }),
                            Action::Relayout => {
                                if let Engine::Epub(view) = &c.engine {
                                    view.relayout();
                                }
                            }
                        }
                    }
                };
                let opened = open_book(
                    outbox,
                    kept,
                    id,
                    saved,
                    *settings.peek(),
                    fraction,
                    page,
                    back,
                    alive.clone(),
                    bytes,
                    handler,
                )
                .await;
                match opened {
                    Ok(o) if alive.get() => {
                        let at = o.core.engine.locator();
                        let opened_core = o.core.clone();
                        *weak.borrow_mut() = Rc::downgrade(&o.core);
                        toc.set(o.toc);
                        *core.borrow_mut() = Some(o.core);
                        phase.set(Phase::Reading);
                        if kept {
                            check_place_later(id, live_api, alive.clone(), core.clone(), offer);
                        }
                        after_open(
                            id,
                            head.title.clone(),
                            KeptFormat::Epub,
                            api.clone(),
                            opened_core,
                            auto,
                        );
                        platform::info(&format!(
                            "pharos: reader opened item={id} format=epub from={from} bytes={length} ms={:.0} resumed={} at={} version={}",
                            platform::now_ms() - began,
                            saved.is_some(),
                            at,
                            version_log
                        ));
                    }
                    Ok(o) => o.core.engine.unmount(),
                    Err(message) => {
                        platform::warn(&format!(
                            "pharos: reader failed item={id} bytes={length} error={message}"
                        ));
                        phase.set(Phase::Failed(message));
                    }
                }
            });
        }
    });

    // Held for the screen's life; each removes its listener on drop.
    use_hook({
        let (alive, core) = (alive.clone(), core.clone());
        move || {
            let key_alive = alive.clone();
            let key_core = core.clone();
            let keys = KeyWatch::new(move |press| {
                if !key_alive.get() || platform::dialog_open() {
                    return false;
                }
                let held = key_core.borrow().clone();
                if let (Some(forward), Some(Engine::Epub(view))) =
                    (link_key(press), held.as_ref().map(|c| &c.engine))
                {
                    if panel.peek().is_some() {
                        return false;
                    }
                    let moved = view.focus_link(forward);
                    platform::info(&format!(
                        "pharos: reader link focus item={id} forward={forward} moved={moved}"
                    ));
                    // Up past the first link leaves the links, so the next
                    // Down starts from the top of the page again.
                    if !moved && !forward {
                        platform::focus_by_id(ROOT_ID);
                    }
                    return moved;
                }
                // A fit-width PDF also takes the vertical arrows, so the
                // press is read per engine; Escape is common.
                let pdf_press = match held.as_ref().map(|c| &c.engine) {
                    Some(Engine::Pages(pdf)) => Some(pdf_key(press, pdf.fit(), pdf.host_scroll())),
                    _ => None,
                };
                let action = key_action(press);
                if action.is_none() && pdf_press.flatten().is_none() {
                    return false;
                }
                if action == Some(KeyAction::Escape) {
                    if panel.peek().is_some() {
                        let mut open = panel;
                        open.set(None);
                        platform::focus_by_id(ROOT_ID);
                    } else {
                        leave(nav, id);
                    }
                    return true;
                }
                if panel.peek().is_some() {
                    return false;
                }
                let Some(c) = held else {
                    return false;
                };
                if let Some(Some(PdfKey::Scroll(dy))) = pdf_press {
                    if let Engine::Pages(pdf) = &c.engine {
                        pdf.scroll_by(dy);
                    }
                    return true;
                }
                let forward = match pdf_press {
                    Some(Some(PdfKey::Turn(forward))) => forward,
                    Some(_) => return false,
                    None => action == Some(KeyAction::Next),
                };
                platform::spawn_detached(async move {
                    c.turn(forward).await;
                });
                true
            });
            let sel_core = core.clone();
            let mut selection = selection;
            let watch = SelectionWatch::new(move || {
                let held = sel_core.borrow().clone();
                let now = match held.as_ref().map(|c| &c.engine) {
                    Some(Engine::Epub(view)) => view.selection(),
                    _ => None,
                };
                if *selection.peek() != now {
                    selection.set(now);
                }
            });
            let (hide_core, hidden_core) = (core.clone(), core);
            let hide = platform::on_page_hide(move || flush(&hide_core));
            let lifecycle = platform::on_page_lifecycle(move || flush(&hidden_core), || {});
            Rc::new((keys, hide, lifecycle, watch))
        }
    });

    use_drop({
        let (alive, core) = (alive.clone(), core.clone());
        move || {
            alive.set(false);
            let held = core.borrow_mut().take();
            if let Some(c) = held {
                c.save(true);
                c.engine.unmount();
            }
        }
    });

    let apply = EventHandler::new({
        let core = core.clone();
        move |next: ReaderSettings| {
            settings.set(next);
            if let Err(e) = platform::store_theme(SETTINGS_KEY, &next.to_text()) {
                platform::warn(&format!("pharos: reader settings write failed error={e}"));
            }
            let held = core.borrow().clone();
            if let Some(c) = held {
                c.apply_settings(next);
            }
        }
    });
    let jump = EventHandler::new({
        let core = core.clone();
        move |target: Target| {
            panel.set(None);
            platform::focus_by_id(ROOT_ID);
            let held = core.borrow().clone();
            if let Some(c) = held {
                platform::spawn_detached(async move { c.go(&target, JumpVia::Contents).await });
            }
        }
    });

    let offline = {
        let _ = outbox.changed.read();
        load_pending().contains(id)
    };
    let current = *settings.read();
    let page_background = view_settings(current).theme.background;
    let shown = phase.read().clone();
    let label = progress_label(*fraction.read(), *page.read());
    let width = format!("width: {}%", super::reader::percent(*fraction.read()));
    let open = *panel.read();
    let pdf = *is_pdf.read();
    let host_class = if pdf {
        "pharos-reader-host pharos-reader-host-pdf"
    } else {
        "pharos-reader-host"
    };
    let host_font = if pdf {
        String::new()
    } else {
        format!("font-size: {}px", current.font_px)
    };
    let tap = EventHandler::new({
        let (core, swiped) = (core.clone(), swiped.clone());
        move |x: f64| {
            if swiped.replace(false) {
                return;
            }
            let Some(action) = tap_action(x) else {
                return;
            };
            let held = core.borrow().clone();
            if let Some(c) = held {
                platform::spawn_detached(async move {
                    c.turn(action == KeyAction::Next).await;
                });
            }
        }
    });
    let swipe = EventHandler::new({
        let (core, swiped) = (core.clone(), swiped.clone());
        move |dx: f64| {
            let Some(action) = swipe_action(dx) else {
                return;
            };
            swiped.set(true);
            let held = core.borrow().clone();
            if let Some(c) = held {
                platform::spawn_detached(async move {
                    c.turn(action == KeyAction::Next).await;
                });
            }
        }
    });
    let online = notes.online();
    let busy = *notes.busy.read();
    let bookmark_here = EventHandler::new({
        let core = core.clone();
        move |_: ()| {
            let held = core.borrow().clone();
            let Some(c) = held else {
                return;
            };
            let locator = c.engine.locator();
            if locator.len() > annotate::MAX_LOCATOR_BYTES {
                note_log(
                    annotate::Action::Add,
                    id,
                    Some(AnnotationKind::Bookmark),
                    annotate::Outcome::Invalid,
                    &format!("locator_bytes is {}", locator.len()),
                );
                return;
            }
            notes.add(
                NewAnnotation {
                    kind: AnnotationKind::Bookmark,
                    place: AnnotationPlace::Locator(locator),
                    end_locator: String::new(),
                    quote: String::new(),
                    note: String::new(),
                },
                || {},
            );
        }
    });
    let add_highlight = move |sel: Selected, note: String| {
        let note = note.trim().to_owned();
        if annotate::note_too_long(&note) {
            return;
        }
        notes.add(
            NewAnnotation {
                kind: annotate::highlight_kind(&note),
                place: AnnotationPlace::Locator(sel.start.to_string()),
                end_locator: sel.end.to_string(),
                quote: annotate::quote_of(&sel.text),
                note,
            },
            move || {
                clear_selection();
                draft.set(None);
            },
        );
    };
    let go_place = EventHandler::new({
        let core = core.clone();
        move |(locator, via): (String, &'static str)| {
            panel.set(None);
            platform::focus_by_id(ROOT_ID);
            let held = core.borrow().clone();
            if let Some(c) = held {
                platform::spawn_detached(async move { c.go_place(&locator, via).await });
            }
        }
    });
    let run_search = EventHandler::new({
        let (core, run) = (core.clone(), search_run.clone());
        move |_: ()| {
            let (generation, wanted) = run.start(&query.peek());
            hits.set(Vec::new());
            if wanted.is_empty() {
                search_line.set(Some("Type a word or phrase to look for.".to_owned()));
                return;
            }
            let held = core.borrow().clone();
            let Some(c) = held else {
                return;
            };
            search_line.set(Some("Searching…".to_owned()));
            let run = run.clone();
            spawn(async move {
                let Engine::Epub(view) = &c.engine else {
                    return;
                };
                let began = platform::now_ms();
                let book = view.book();
                let sections = book.spine().len();
                let mut found: Vec<(Locator, String)> = Vec::new();
                let mut unreadable = 0usize;
                for spine in 0..sections {
                    if !run.is_current(generation) {
                        return;
                    }
                    let left = (annotate::SEARCH_CAP + 1).saturating_sub(found.len());
                    match book.section(spine) {
                        Ok(section) => {
                            let at = u32::try_from(spine).unwrap_or(u32::MAX);
                            found.extend(
                                super::reader::find_in_text(&section.text(), &wanted, left)
                                    .into_iter()
                                    .map(|h| {
                                        (
                                            Locator {
                                                spine: at,
                                                offset: h.offset,
                                            },
                                            h.snippet,
                                        )
                                    }),
                            );
                        }
                        Err(_) => unreadable += 1,
                    }
                    if found.len() > annotate::SEARCH_CAP {
                        break;
                    }
                    // One section at a time, so the page stays responsive.
                    platform::sleep_ms(0).await;
                }
                let capped = found.len() > annotate::SEARCH_CAP;
                found.truncate(annotate::SEARCH_CAP);
                platform::info(&format!(
                    "pharos: reader search item={id} query_chars={} sections={sections} unreadable={unreadable} hits={} capped={capped} ms={:.0}",
                    wanted.len(),
                    found.len(),
                    platform::now_ms() - began
                ));
                if run.is_current(generation) {
                    search_line.set(Some(super::reader::search_summary(found.len(), capped)));
                    hits.set(found);
                }
            });
        }
    });
    let shown_notes = {
        let list = notes.shown();
        let toc = toc.read();
        let fits = |a: &Annotation| match annotate::spot(a) {
            annotate::Spot::Text(_) => !pdf,
            annotate::Spot::Page(_) => pdf,
            _ => false,
        };
        let row = |a: &Annotation| {
            let locator = match &a.place {
                AnnotationPlace::Locator(l) => l.clone(),
                AnnotationPlace::TimeMs(_) => String::new(),
            };
            let place = super::reader::place_label(annotate::spot(a), &toc);
            (
                a.clone(),
                locator,
                place,
                annotate::when_label(a.created_at_ms),
            )
        };
        let bookmarks: Vec<_> = list
            .iter()
            .filter(|a| a.kind == AnnotationKind::Bookmark && fits(a))
            .map(row)
            .collect();
        let marked: Vec<_> = list
            .iter()
            .filter(|a| a.kind != AnnotationKind::Bookmark && fits(a))
            .map(row)
            .collect();
        // Made on the Kobo (V1589): listed, with no jump, since its places
        // are the Kobo reader's own.
        let kobo = |a: &Annotation| annotate::spot(a) == annotate::Spot::Kobo;
        let from_kobo: Vec<_> = list.iter().filter(|a| kobo(a)).map(row).collect();
        let elsewhere = list.iter().filter(|a| !fits(a) && !kobo(a)).count();
        (bookmarks, marked, from_kobo, elsewhere)
    };
    let (bookmarks, marked, from_kobo, elsewhere) = shown_notes;
    let selected = selection.read().clone();
    let problem = notes.problem.read().clone();
    let stale = *notes.stale.read();
    let writing = draft
        .read()
        .clone()
        .filter(|d| annotate::owned_by(d.owner.as_ref(), annotate::current_scope().as_ref()));
    let toggle = EventHandler::new(move |which: Panel| {
        let next = if *panel.peek() == Some(which) {
            None
        } else {
            Some(which)
        };
        panel.set(next);
        if next.is_none() {
            platform::focus_by_id(ROOT_ID);
        }
    });
    rsx! {
        div { class: "pharos-reader", id: ROOT_ID, tabindex: "-1",
            div { class: "pharos-reader-top",
                button {
                    class: "pharos-control",
                    r#type: "button",
                    aria_label: "Back",
                    onclick: move |_| leave(nav, id),
                    "←"
                }
                h2 { class: "pharos-reader-title", "{title}" }
                if pdf {
                    button {
                        class: "pharos-control",
                        r#type: "button",
                        aria_label: "Fit width",
                        aria_pressed: "{current.pdf_fit == PdfFit::Width}",
                        onclick: move |_| apply.call(ReaderSettings { pdf_fit: current.pdf_fit.toggled(), ..current }),
                        "{PdfFit::Width.label()}"
                    }
                    button {
                        class: "pharos-control",
                        r#type: "button",
                        aria_label: "Notes",
                        aria_pressed: "{open == Some(Panel::Notes)}",
                        onclick: move |_| toggle.call(Panel::Notes),
                        "Notes"
                    }
                } else {
                    if back.read().is_some() {
                        button {
                            class: "pharos-control pharos-reader-return",
                            r#type: "button",
                            title: "Return to where you were before the link",
                            onclick: {
                                let core = core.clone();
                                move |_| {
                                    let held = core.borrow().clone();
                                    if let Some(c) = held {
                                        platform::spawn_detached(async move { c.go_back().await });
                                    }
                                }
                            },
                            "↩ Return"
                        }
                    }
                    button {
                        class: "pharos-control",
                        r#type: "button",
                        aria_label: "Contents",
                        aria_pressed: "{open == Some(Panel::Contents)}",
                        onclick: move |_| toggle.call(Panel::Contents),
                        "Contents"
                    }
                    button {
                        class: "pharos-control",
                        r#type: "button",
                        aria_label: "Notes",
                        aria_pressed: "{open == Some(Panel::Notes)}",
                        onclick: move |_| toggle.call(Panel::Notes),
                        "Notes"
                    }
                    if let Some(sel) = selected.clone() {
                        // Pressing these must not move the selection they act on.
                        button {
                            class: "pharos-control",
                            r#type: "button",
                            disabled: !online || busy,
                            title: if online { "Highlight the selected text" } else { annotate::NEEDS_CONNECTION },
                            onmousedown: move |e| e.prevent_default(),
                            onclick: {
                                let sel = sel.clone();
                                move |_| add_highlight(sel.clone(), String::new())
                            },
                            "Highlight"
                        }
                        button {
                            class: "pharos-control",
                            r#type: "button",
                            disabled: !online || busy,
                            title: if online { "Add a note to the selected text" } else { annotate::NEEDS_CONNECTION },
                            onmousedown: move |e| e.prevent_default(),
                            onclick: move |_| {
                                draft.set(Some(Draft { owner: notes.own(), editing: None, selected: Some(sel.clone()), text: String::new() }));
                                panel.set(Some(Panel::Notes));
                            },
                            "Add note"
                        }
                    }
                    button {
                        class: "pharos-control",
                        r#type: "button",
                        aria_label: "Text settings",
                        aria_pressed: "{open == Some(Panel::Text)}",
                        onclick: move |_| toggle.call(Panel::Text),
                        "Aa"
                    }
                }
            }
            if let Some(place) = offer.read().clone() {
                div { class: "pharos-reader-offer", role: "status",
                    span { "{offer_label(place.fraction)}" }
                    if offer_failed() {
                        span { class: "pharos-reader-offer-error", role: "alert",
                            "Couldn't go there in this copy. Try again, or stay."
                        }
                    }
                    button {
                        class: "pharos-control",
                        r#type: "button",
                        onclick: {
                            let (core, place) = (core.clone(), place.clone());
                            move |_| {
                                let mut offer = offer;
                                let mut offer_failed = offer_failed;
                                let held = core.borrow().clone();
                                let Some(c) = held else {
                                    return;
                                };
                                offer.set(None);
                                offer_failed.set(false);
                                let place = place.clone();
                                platform::spawn_detached(async move {
                                    match c.adopt(&place).await {
                                        // Answered once it went: a Go that
                                        // failed stays on offer.
                                        // A later open (Contents) took over:
                                        // the reader chose elsewhere, so the
                                        // offer is neither kept nor answered.
                                        // So too when the reader closed.
                                        Ok(false) => platform::info(&format!(
                                            "pharos: reader move to the server place superseded item={id} closed={}",
                                            !c.alive.get()
                                        )),
                                        Ok(true) => {
                                            answer_offer(&offer_user(), id, &place, true);
                                            platform::info(&format!(
                                                "pharos: reader moved to the server place item={id} fraction={:.3} read_at={}",
                                                place.fraction, place.read_at_ms
                                            ));
                                        }
                                        Err(e) => {
                                            platform::warn(&format!(
                                                "pharos: reader could not move to the server place item={id} error={e}"
                                            ));
                                            // Not onto a reader that closed.
                                            if c.alive.get() {
                                                offer.set(Some(place));
                                                offer_failed.set(true);
                                            }
                                        }
                                    }
                                });
                            }
                        },
                        "Go there"
                    }
                    button {
                        class: "pharos-control",
                        r#type: "button",
                        onclick: move |_| {
                            let mut offer = offer;
                            offer.set(None);
                            let mut offer_failed = offer_failed;
                            offer_failed.set(false);
                            answer_offer(&offer_user(), id, &place, false);
                        },
                        "Stay"
                    }
                }
            }
            // The page theme fills the stage; the host, one measure wide at
            // the text size, sits in its middle.
            div { class: "pharos-reader-stage", style: "background: {page_background}",
                div {
                    class: host_class,
                    id: HOST_ID,
                    style: "{host_font}",
                    onpointerdown: {
                        let swipe_from = swipe_from.clone();
                        let swiped = swiped.clone();
                        move |e| {
                            // Chrome sends no click after a touch that moved,
                            // so a swipe's flag must not outlive the next press.
                            swiped.set(false);
                            swipe_from.set(e.client_coordinates().x);
                        }
                    },
                    onpointerup: {
                        let swipe_from = swipe_from.clone();
                        move |e| {
                            // A mouse drag is not a swipe, as in quire-web.
                            let dx = e.client_coordinates().x - swipe_from.replace(f64::NAN);
                            if pdf && e.pointer_type() != "mouse" {
                                swipe.call(dx);
                            }
                        }
                    },
                    onclick: move |e| {
                        if !pdf {
                            return;
                        }
                        let Some(host) = web_sys::window()
                            .and_then(|w| w.document())
                            .and_then(|d| d.get_element_by_id(HOST_ID))
                        else {
                            return;
                        };
                        let rect = host.get_bounding_client_rect();
                        tap.call((e.client_coordinates().x - rect.left()) / rect.width().max(1.0));
                    },
                }
            }
            div {
                class: "pharos-reader-progress",
                role: "progressbar",
                aria_label: "Progress through the book",
                aria_valuemin: "0",
                aria_valuemax: "100",
                aria_valuenow: "{super::reader::percent(*fraction.read())}",
                div { class: "pharos-reader-progress-bar", style: "{width}" }
                if offline {
                    span { class: "pharos-reader-offline", role: "status", "{OFFLINE_NOTE}" }
                }
                span { class: "pharos-reader-progress-label", "{label}" }
            }
            match shown {
                Phase::Loading => rsx! {
                    p { class: "pharos-reader-note", role: "status", "Opening the book…" }
                },
                Phase::Failed(message) => rsx! {
                    div { class: "pharos-reader-note", role: "alert",
                        p { "{message}" }
                        a {
                            class: "pharos-button",
                            href: version_href(id, &book_version.read()),
                            download: "",
                            "Download"
                        }
                    }
                },
                Phase::Reading => rsx! {},
            }
            if open == Some(Panel::Contents) {
                nav { class: "pharos-reader-panel", aria_label: "Table of contents",
                    ul {
                        for (i, row) in toc.read().iter().cloned().enumerate() {
                            li { key: "{i}", style: "padding-left: {row.depth}rem",
                                match row.target.clone() {
                                    Some(target) => rsx! {
                                        button {
                                            class: "pharos-reader-toc-row",
                                            r#type: "button",
                                            onclick: move |_| jump.call(target.clone()),
                                            "{row.title}"
                                        }
                                    },
                                    None => rsx! { span { class: "pharos-muted", "{row.title}" } },
                                }
                            }
                        }
                    }
                }
            }
            if open == Some(Panel::Notes) {
                div { class: "pharos-reader-panel pharos-reader-notes", role: "region", aria_label: "Notes",
                    if let Some(message) = problem.clone() {
                        p { class: "pharos-reader-notes-problem", role: "alert", "{message}" }
                    }
                    if stale {
                        p { class: "pharos-muted", role: "status", "Showing the ones saved on this device from the last time they loaded." }
                    }
                    h3 { class: "pharos-reader-notes-heading", "Bookmarks" }
                    button {
                        class: "pharos-button-secondary is-small",
                        r#type: "button",
                        disabled: !online || busy,
                        onclick: move |_| bookmark_here.call(()),
                        "Bookmark this page"
                    }
                    if !online {
                        p { class: "pharos-muted", "{annotate::NEEDS_CONNECTION}" }
                    }
                    if bookmarks.is_empty() {
                        p { class: "pharos-muted", "No bookmarks yet." }
                    }
                    ul {
                        for (a, locator, place, when) in bookmarks {
                            li { key: "{a.id}", class: "pharos-reader-note-row",
                                button {
                                    class: "pharos-reader-toc-row",
                                    r#type: "button",
                                    onclick: move |_| go_place.call((locator.clone(), "bookmark")),
                                    "{place} · {when}"
                                }
                                button {
                                    class: "pharos-button-quiet is-small",
                                    r#type: "button",
                                    aria_label: "Remove the bookmark at {place}",
                                    disabled: !online || busy,
                                    onclick: move |_| notes.remove(a.id),
                                    "Remove"
                                }
                            }
                        }
                    }
                    h3 { class: "pharos-reader-notes-heading", "Search" }
                    if pdf {
                        p { class: "pharos-muted", "{super::reader::PDF_SEARCH_NOTE}" }
                    } else {
                        form {
                            class: "pharos-reader-search",
                            role: "search",
                            onsubmit: move |e| {
                                e.prevent_default();
                                run_search.call(());
                            },
                            input {
                                r#type: "search",
                                aria_label: "Search in this book",
                                placeholder: "Search in this book",
                                value: "{query}",
                                oninput: move |e| query.set(e.value()),
                            }
                            button { class: "pharos-button-secondary is-small", r#type: "submit", "Search" }
                        }
                        if let Some(line) = search_line.read().clone() {
                            p { class: "pharos-muted", role: "status", "{line}" }
                        }
                        ul {
                            for (i, (at, snippet)) in hits.read().iter().cloned().enumerate() {
                                li { key: "{i}",
                                    button {
                                        class: "pharos-reader-toc-row",
                                        r#type: "button",
                                        onclick: move |_| go_place.call((at.to_string(), "search")),
                                        span { class: "pharos-muted", "{super::reader::place_label(annotate::Spot::Text(at), &toc.read())} · " }
                                        "{snippet}"
                                    }
                                }
                            }
                        }
                    }
                    h3 { class: "pharos-reader-notes-heading", "Highlights and notes" }
                    if pdf {
                        p { class: "pharos-muted", "{super::reader::PDF_HIGHLIGHT_NOTE}" }
                    } else {
                        if marked.is_empty() && writing.is_none() {
                            p { class: "pharos-muted", "Select text on the page, then choose Highlight or Add note at the top." }
                        }
                        if let Some(d) = writing.clone() {
                            div { class: "pharos-reader-note-draft", role: "group", aria_label: "Note",
                                if let Some(sel) = &d.selected {
                                    blockquote { "{annotate::quote_of(&sel.text)}" }
                                }
                                textarea {
                                    aria_label: "Your note",
                                    rows: "4",
                                    value: "{d.text}",
                                    oninput: move |e| {
                                        let text = e.value();
                                        draft.with_mut(|d| {
                                            if let Some(d) = d {
                                                d.text = text;
                                            }
                                        });
                                    },
                                }
                                if annotate::note_too_long(&d.text) {
                                    p { role: "alert", "The note is {d.text.len()} bytes; at most {annotate::MAX_NOTE_BYTES} are kept." }
                                }
                                button {
                                    class: "pharos-button-secondary is-small",
                                    r#type: "button",
                                    disabled: !online || busy || annotate::note_too_long(&d.text),
                                    onclick: {
                                        let d = d.clone();
                                        move |_| match (d.editing, d.selected.clone()) {
                                            (Some(aid), _) => notes.edit(aid, d.text.trim().to_owned(), move || draft.set(None)),
                                            (None, Some(sel)) => add_highlight(sel, d.text.clone()),
                                            (None, None) => draft.set(None),
                                        }
                                    },
                                    "Save"
                                }
                                button {
                                    class: "pharos-button-quiet is-small",
                                    r#type: "button",
                                    onclick: move |_| draft.set(None),
                                    "Cancel"
                                }
                                if !online {
                                    p { class: "pharos-muted", "{annotate::NEEDS_CONNECTION}" }
                                }
                            }
                        }
                        ul {
                            for (a, locator, place, when) in marked {
                                li { key: "{a.id}", class: "pharos-reader-note-row",
                                    button {
                                        class: "pharos-reader-toc-row",
                                        r#type: "button",
                                        onclick: move |_| go_place.call((locator.clone(), "highlight")),
                                        span { class: "pharos-muted", "{annotate::kind_title(a.kind)} · {place} · {when}" }
                                        if !a.quote.is_empty() {
                                            q { class: "pharos-reader-note-quote", "{a.quote}" }
                                        }
                                        if !a.note.is_empty() {
                                            span { class: "pharos-reader-note-text", "{a.note}" }
                                        }
                                    }
                                    button {
                                        class: "pharos-button-quiet is-small",
                                        r#type: "button",
                                        aria_label: "Edit the note at {place}",
                                        disabled: !online || busy,
                                        onclick: {
                                            let (aid, text) = (a.id, a.note.clone());
                                            move |_| draft.set(Some(Draft { owner: notes.own(), editing: Some(aid), selected: None, text: text.clone() }))
                                        },
                                        if a.note.is_empty() { "Add note" } else { "Edit note" }
                                    }
                                    button {
                                        class: "pharos-button-quiet is-small",
                                        r#type: "button",
                                        aria_label: "Remove the highlight at {place}",
                                        disabled: !online || busy,
                                        onclick: move |_| notes.remove(a.id),
                                        "Remove"
                                    }
                                }
                            }
                        }
                    }
                    if !from_kobo.is_empty() {
                        p { class: "pharos-muted", "From the Kobo" }
                        ul {
                            for (a, _locator, place, when) in from_kobo {
                                li { key: "{a.id}", class: "pharos-reader-note-row",
                                    span { class: "pharos-muted", "{annotate::kind_title(a.kind)} · {place} · {when}" }
                                    if !a.note.is_empty() {
                                        span { class: "pharos-reader-note-text", "{a.note}" }
                                    }
                                }
                            }
                        }
                    }
                    if elsewhere > 0 {
                        p { class: "pharos-muted", "{elsewhere} more are in another format of this book." }
                    }
                }
            }
            if open == Some(Panel::Text) {
                div { class: "pharos-reader-panel", role: "region", aria_label: "Text settings",
                    div { class: "pharos-reader-setting",
                        span { "Text size" }
                        button {
                            class: "pharos-control",
                            r#type: "button",
                            aria_label: "Smaller text",
                            disabled: !current.can_step_font(-1),
                            onclick: move |_| apply.call(current.font_step(-1)),
                            "A−"
                        }
                        span { class: "pharos-reader-size", aria_label: "Text size in pixels", "{current.font_px}" }
                        button {
                            class: "pharos-control",
                            r#type: "button",
                            aria_label: "Larger text",
                            disabled: !current.can_step_font(1),
                            onclick: move |_| apply.call(current.font_step(1)),
                            "A+"
                        }
                    }
                    div { class: "pharos-reader-setting", role: "group", aria_label: "Typeface",
                        span { "Typeface" }
                        for face in Typeface::ALL {
                            button {
                                class: "pharos-control",
                                r#type: "button",
                                aria_pressed: "{current.typeface == face}",
                                onclick: move |_| apply.call(ReaderSettings { typeface: face, ..current }),
                                "{face.label()}"
                            }
                        }
                    }
                    div { class: "pharos-reader-setting", role: "group", aria_label: "Line spacing",
                        span { "Line spacing" }
                        for h in LINE_HEIGHTS {
                            button {
                                class: "pharos-control",
                                r#type: "button",
                                aria_pressed: "{current.line_height_x10 == h}",
                                onclick: move |_| apply.call(ReaderSettings { line_height_x10: h, ..current }),
                                "{h / 10}.{h % 10}"
                            }
                        }
                    }
                    div { class: "pharos-reader-setting", role: "group", aria_label: "Margins",
                        span { "Margins" }
                        for m in MARGINS {
                            button {
                                class: "pharos-control",
                                r#type: "button",
                                aria_pressed: "{current.margin_px == m}",
                                onclick: move |_| apply.call(ReaderSettings { margin_px: m, ..current }),
                                "{margin_label(m)}"
                            }
                        }
                    }
                    div { class: "pharos-reader-setting", role: "group", aria_label: "Page theme",
                        span { "Page" }
                        for theme in PageTheme::ALL {
                            button {
                                class: "pharos-control",
                                r#type: "button",
                                aria_pressed: "{current.theme == theme}",
                                onclick: move |_| apply.call(ReaderSettings { theme, ..current }),
                                "{theme.label()}"
                            }
                        }
                    }
                }
            }
        }
    }
}
