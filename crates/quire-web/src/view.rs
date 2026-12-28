//! A book drawn into a shadow root, one CSS column per page.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use quire::{Content, El, Locator, PageSize, Publication, Target, Value};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    Blob, BlobPropertyBag, Document, Element, Event, EventTarget, FontFace, FontFaceDescriptors,
    HtmlElement, HtmlImageElement, KeyboardEvent, MouseEvent, PointerEvent, Range, ResizeObserver,
    ShadowRoot, ShadowRootInit, ShadowRootMode, Text, Url,
};

use crate::layout::{self, Columns, Fit};
use crate::settings::Settings;

/// What a click, swipe or resize inside the view asks for. The view never
/// acts on these itself; the caller decides (and may ignore them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Next,
    Prev,
    /// A link inside the book was followed.
    Jump(Target),
    /// The view changed size; call [`View::relayout`].
    Relayout,
}

/// A stretch of the section shown that the reader selected, from
/// [`View::selection`]. `start` and `end` are in the same section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selected {
    pub start: Locator,
    pub end: Locator,
    /// The selected text, as [`quire::Section::text`] spells it.
    pub text: String,
}

/// The name of the view's marks in the document's highlight registry, and
/// of the `::highlight()` rule that colours them.
const MARK_NAME: &str = "quire-mark";

/// How a mark is drawn. A host page can recolour it through the
/// `--quire-mark` custom property, which crosses the shadow boundary.
const MARK_CSS: &str =
    "::highlight(quire-mark) { background-color: var(--quire-mark, rgba(255, 200, 0, 0.35)); }";

/// Where [`View::go`] put the reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Landed {
    /// At the section's start: the target named no element.
    Start,
    /// On the page holding the element the target names.
    Target,
    /// At the section's start, because no element has the target's id.
    MissingTarget,
}

impl Landed {
    /// A stable name for logs.
    pub fn label(self) -> &'static str {
        match self {
            Landed::Start => "start",
            Landed::Target => "target",
            Landed::MissingTarget => "missing_target",
        }
    }
}

/// Where in a section to open it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Start {
    Beginning,
    End,
    /// A [`Locator::offset`].
    Offset(u32),
    /// An element id.
    Fragment(String),
    /// This share of the section's text, in millionths (spec 051 FR-106).
    Within(u32),
}

#[derive(Debug, thiserror::Error)]
pub enum ViewError {
    #[error(transparent)]
    Section(#[from] quire::SectionError),
    #[error("browser: {0}")]
    Js(String),
}

impl From<JsValue> for ViewError {
    fn from(v: JsValue) -> Self {
        ViewError::Js(v.as_string().unwrap_or_else(|| format!("{v:?}")))
    }
}

type Actions = Rc<RefCell<Option<Rc<dyn Fn(Action)>>>>;
type Listener = (&'static str, Closure<dyn FnMut(Event)>);
type Observer = (ResizeObserver, Closure<dyn FnMut()>);

/// A swipe shorter than this is a tap.
const SWIPE_PX: f64 = 40.0;

/// Space kept around a fixed-layout page. Small, because such a page carries
/// its own margins and every pixel of a phone screen counts.
const FIXED_GUTTER_PX: f64 = 8.0;

/// A handle to a mounted book; clones share it. Dropping the last one, or
/// [`View::unmount`], removes its nodes, listeners, observer and `blob:` URLs.
#[derive(Clone)]
pub struct View(Rc<Inner>);

/// A [`View`] that does not keep it alive, for the [`View::on_action`]
/// callback to hold (a `View` there would keep itself alive forever).
#[derive(Clone)]
pub struct WeakView(std::rc::Weak<Inner>);

impl WeakView {
    pub fn upgrade(&self) -> Option<View> {
        self.0.upgrade().map(View)
    }
}

struct Inner {
    book: Rc<Publication>,
    document: Document,
    host: Element,
    shadow: ShadowRoot,
    sheets: HtmlElement,
    frame: HtmlElement,
    strip: HtmlElement,
    settings: RefCell<Settings>,
    state: RefCell<State>,
    blobs: RefCell<HashMap<String, Option<String>>>,
    /// The book's own fonts, added to the document's font set (a browser
    /// ignores `@font-face` inside a shadow root), by family and sources.
    fonts: RefCell<HashMap<String, FontFace>>,
    actions: Actions,
    listeners: RefCell<Vec<Listener>>,
    observer: RefCell<Option<Observer>>,
    /// Bumped by every [`View::open`]; an open that finds it changed after
    /// waiting for images was superseded and stops.
    generation: Cell<u64>,
    opening: Cell<bool>,
    /// The ranges [`View::set_marks`] was given, drawn wherever their
    /// section is shown.
    marks: RefCell<Vec<(Locator, Locator)>>,
    /// The `Highlight` this view put in the document's registry. The registry
    /// is shared, so only this one is this view's to delete.
    highlight: RefCell<Option<JsValue>>,
    /// Set by the first teardown; a later one does nothing.
    torn: Cell<bool>,
}

#[derive(Default)]
struct State {
    spine: usize,
    page: u32,
    pages: u32,
    /// The reader's place: the first character of the page they turned to,
    /// or the exact place they opened. A relayout shows the page holding it
    /// and does not move it, so repeated relayouts cannot drift.
    anchor: usize,
    /// In a section with no text, where `anchor` names nothing: the
    /// reader's place as millionths of the way through its pages, which a
    /// relayout returns to instead.
    page_share: u64,
    columns: Option<Columns>,
    nodes: Vec<Text>,
    starts: Vec<usize>,
    lens: Vec<usize>,
    len: usize,
    /// The section is a fixed-layout page of this size, drawn whole.
    fixed: Option<PageSize>,
}

impl View {
    /// Mounts `book` into an open shadow root on `host`, replacing anything
    /// a previous view left there. The host's size is the page size; style
    /// it from outside. Nothing is shown until [`View::open`].
    pub fn mount(
        host: &Element,
        book: Rc<Publication>,
        settings: Settings,
    ) -> Result<View, ViewError> {
        let document = host
            .owner_document()
            .ok_or_else(|| ViewError::Js("host is not in a document".into()))?;
        let shadow = match host.shadow_root() {
            Some(s) => s,
            None => host.attach_shadow(&ShadowRootInit::new(ShadowRootMode::Open))?,
        };
        shadow.set_inner_html("");
        let sheets = div(&document, "quire-sheets")?;
        let frame = div(&document, "quire-frame")?;
        let strip = div(&document, "quire-strip")?;
        frame.append_child(&strip)?;
        shadow.append_child(&sheets)?;
        shadow.append_child(&frame)?;

        let inner = Rc::new(Inner {
            book,
            document,
            host: host.clone(),
            shadow,
            sheets,
            frame,
            strip,
            settings: RefCell::new(settings),
            state: RefCell::new(State::default()),
            blobs: RefCell::new(HashMap::new()),
            fonts: RefCell::new(HashMap::new()),
            actions: Rc::new(RefCell::new(None)),
            listeners: RefCell::new(Vec::new()),
            observer: RefCell::new(None),
            generation: Cell::new(0),
            opening: Cell::new(false),
            marks: RefCell::new(Vec::new()),
            highlight: RefCell::new(None),
            torn: Cell::new(false),
        });
        inner.listen()?;
        inner.observe()?;
        Ok(View(inner))
    }

    /// Where clicks, swipes, link follows and resizes are reported. A
    /// callback that needs the view should capture [`View::downgrade`].
    pub fn on_action(&self, f: impl Fn(Action) + 'static) {
        *self.0.actions.borrow_mut() = Some(Rc::new(f));
    }

    pub fn downgrade(&self) -> WeakView {
        WeakView(Rc::downgrade(&self.0))
    }

    /// Removes the view now, as dropping its last handle would.
    pub fn unmount(&self) {
        self.0.teardown();
    }

    /// How many opens have begun: an open that ends with this moved on
    /// was superseded by a later one (or a page turn across sections).
    pub fn opens(&self) -> u64 {
        self.0.generation.get()
    }

    pub fn book(&self) -> &Publication {
        &self.0.book
    }

    /// Opens reading-order item `spine` at `start`. Waits for the section's
    /// images to decode and its fonts to load, since they move text between
    /// pages.
    /// A later `open` (or a page turn across sections) supersedes one still
    /// waiting for images; page turns made meanwhile are ignored.
    pub async fn open(&self, spine: usize, start: Start) -> Result<(), ViewError> {
        let generation = self.0.generation.get().wrapping_add(1);
        self.0.generation.set(generation);
        self.0.opening.set(true);
        let result = self.open_now(spine, start, generation).await;
        if self.0.generation.get() == generation {
            self.0.opening.set(false);
        }
        result
    }

    async fn open_now(&self, spine: usize, start: Start, generation: u64) -> Result<(), ViewError> {
        let section = self.0.book.section(spine)?;
        self.0.build(&section, spine)?;
        self.0.decode_images().await;
        self.0.load_fonts().await;
        if self.0.generation.get() != generation {
            return Ok(());
        }
        self.0.apply_settings();
        self.0.measure();
        let (page, anchor, share) = match start {
            Start::Beginning => (0, Some(0), None),
            Start::End => (self.pages().saturating_sub(1), None, None),
            Start::Offset(o) => (self.0.page_of_offset(o as usize), Some(o as usize), None),
            Start::Fragment(id) => (self.0.page_of_fragment(&id), None, None),
            Start::Within(millionths) => {
                let len = self.0.state.borrow().len as u64;
                let share = u64::from(millionths.min(1_000_000));
                if len == 0 {
                    // No text to measure by (a section of pictures): the
                    // share of its pages instead.
                    (layout::within_pages(self.pages(), share), None, Some(share))
                } else {
                    let offset =
                        usize::try_from(len.saturating_mul(share) / 1_000_000).unwrap_or(0);
                    (self.0.page_of_offset(offset), Some(offset), None)
                }
            }
        };
        self.0.show(page, anchor, share);
        self.0.draw_marks();
        Ok(())
    }

    /// Opens the place a locator names.
    pub async fn go_to(&self, at: Locator) -> Result<(), ViewError> {
        self.open(at.spine as usize, Start::Offset(at.offset)).await
    }

    /// Opens section `spine` at the place `fraction` of the way through the
    /// whole book, kept to that section: for this reader's own place in a
    /// section with no text, whose saved share at the section's last page
    /// is the section's end, not the next one's start.
    pub async fn go_to_fraction_in(&self, spine: usize, fraction: f64) -> Result<(), ViewError> {
        let within = self.0.book.within_section(spine, fraction);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let millionths = (within.clamp(0.0, 1.0) * 1_000_000.0) as u32;
        self.open(spine, Start::Within(millionths)).await
    }

    /// Opens the place `fraction` of the way through the whole book, for a
    /// place saved by a reader whose locators this one cannot read.
    pub async fn go_to_fraction(&self, fraction: f64) -> Result<(), ViewError> {
        let (spine, within) = self.0.book.place_at(fraction);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let millionths = (within.clamp(0.0, 1.0) * 1_000_000.0) as u32;
        self.open(spine, Start::Within(millionths)).await
    }

    /// Opens a link or table-of-contents target, and says whether the
    /// element it names was found.
    pub async fn go(&self, target: &Target) -> Result<Landed, ViewError> {
        let start = target
            .fragment
            .clone()
            .map_or(Start::Beginning, Start::Fragment);
        self.open(target.spine, start).await?;
        Ok(match &target.fragment {
            None => Landed::Start,
            Some(id) if self.0.shadow.get_element_by_id(id).is_some() => Landed::Target,
            Some(_) => Landed::MissingTarget,
        })
    }

    /// Moves the keyboard focus to the next (or previous) link on the page
    /// shown, in reading order, starting from the link focused. `false`
    /// when there is none that way, so the caller can use the key.
    pub fn focus_link(&self, forward: bool) -> bool {
        let links = self.0.links_shown();
        let at = self
            .0
            .shadow
            .active_element()
            .and_then(|a| links.iter().position(|l| AsRef::<Element>::as_ref(l) == &a));
        let next = match (at, forward) {
            (Some(i), true) => i.checked_add(1),
            (Some(i), false) => i.checked_sub(1),
            (None, true) => Some(0),
            (None, false) => links.len().checked_sub(1),
        };
        let Some(link) = next.and_then(|i| links.get(i)) else {
            return false;
        };
        let options = web_sys::FocusOptions::new();
        options.set_prevent_scroll(true);
        // The browser ignores focus on an inert or hidden link without an error.
        link.focus_with_options(&options).is_ok()
            && self
                .0
                .shadow
                .active_element()
                .is_some_and(|a| &a == AsRef::<Element>::as_ref(link))
    }

    /// The link the keyboard focus is on, if it is one of the book's.
    pub fn focused_link(&self) -> Option<Target> {
        self.0
            .shadow
            .active_element()?
            .closest("[data-quire-link]")
            .ok()??
            .get_attribute("data-quire-link")?
            .parse()
            .ok()
    }

    /// The next page, crossing into the next linear section at a section's
    /// end. `false` at the end of the book.
    pub async fn next(&self) -> Result<bool, ViewError> {
        if self.0.opening.get() {
            return Ok(true);
        }
        let (page, pages, spine) = self.0.position();
        if page.saturating_add(1) < pages {
            self.0.show(page.saturating_add(1), None, None);
            return Ok(true);
        }
        let following = self
            .0
            .book
            .spine()
            .iter()
            .enumerate()
            .skip(spine.saturating_add(1))
            .find(|(_, s)| s.linear)
            .map(|(i, _)| i);
        match following {
            Some(i) => self.open(i, Start::Beginning).await.map(|()| true),
            None => Ok(false),
        }
    }

    /// The previous page, crossing back to the previous linear section's last
    /// page. `false` at the start of the book.
    pub async fn prev(&self) -> Result<bool, ViewError> {
        if self.0.opening.get() {
            return Ok(true);
        }
        let (page, _, spine) = self.0.position();
        if page > 0 {
            self.0.show(page.saturating_sub(1), None, None);
            return Ok(true);
        }
        let before = self
            .0
            .book
            .spine()
            .iter()
            .enumerate()
            .take(spine)
            .rev()
            .find(|(_, s)| s.linear)
            .map(|(i, _)| i);
        match before {
            Some(i) => self.open(i, Start::End).await.map(|()| true),
            None => Ok(false),
        }
    }

    /// Lays the section out again (after a resize) and shows the page
    /// holding the reader's place. Does nothing while the host has no size
    /// (`display: none`), so hiding the reader cannot lose the place.
    pub fn relayout(&self) {
        if !self.0.has_size() || self.0.opening.get() {
            return;
        }
        let anchor = self.0.state.borrow().anchor;
        self.0.apply_settings();
        self.0.measure();
        let (len, share, pages) = {
            let s = self.0.state.borrow();
            (s.len, s.page_share, s.pages)
        };
        if len == 0 {
            // No text to hold the place: the same share of the pages, kept
            // as it was, so a layout of fewer pages cannot round it away.
            self.0
                .show(layout::within_pages(pages, share), None, Some(share));
        } else {
            self.0
                .show(self.0.page_of_offset(anchor), Some(anchor), None);
        }
    }

    /// Changes the reader settings, keeping the reader's place.
    pub fn set_settings(&self, settings: Settings) {
        *self.0.settings.borrow_mut() = settings;
        self.relayout();
    }

    /// The reader's place: the first character of the page last turned to,
    /// or the place last opened, unchanged by relayouts.
    pub fn locator(&self) -> Locator {
        let s = self.0.state.borrow();
        Locator {
            spine: u32::try_from(s.spine).unwrap_or(u32::MAX),
            offset: u32::try_from(s.anchor).unwrap_or(u32::MAX),
        }
    }

    /// The first character drawn on the page shown, measured now.
    pub fn first_visible(&self) -> u32 {
        u32::try_from(self.0.first_visible()).unwrap_or(u32::MAX)
    }

    /// Whether the section shown has text: one without (pictures only)
    /// has no offset to name a place by.
    pub fn has_text(&self) -> bool {
        self.0.state.borrow().len > 0
    }

    /// How far through the whole book the page shown starts, from 0 to 1.
    pub fn progress(&self) -> f64 {
        let at = self.locator();
        let (len, share) = {
            let s = self.0.state.borrow();
            (s.len, s.page_share)
        };
        let within = if len == 0 {
            // No text to measure by: the share of its pages shown.
            layout::share_fraction(share)
        } else {
            f64::from(at.offset) / len as f64
        };
        self.0.book.progress(at.spine as usize, within)
    }

    /// The page of the current section that holds `offset`.
    pub fn page_of(&self, offset: u32) -> u32 {
        self.0.page_of_offset(offset as usize)
    }

    /// The page shown in the current section, from 0.
    pub fn page(&self) -> u32 {
        self.0.state.borrow().page
    }

    /// Pages in the current section.
    pub fn pages(&self) -> u32 {
        self.0.state.borrow().pages
    }

    /// The reading-order index shown.
    pub fn spine(&self) -> usize {
        self.0.state.borrow().spine
    }

    /// The text the reader has selected in the section shown, if any. `None`
    /// for an empty selection or one reaching outside the book's text.
    pub fn selection(&self) -> Option<Selected> {
        self.0.selection()
    }

    /// Marks these ranges (each from its start to its end, possibly across
    /// sections) in whatever section is shown, now and after every open,
    /// without changing the page's nodes, so offsets stay as they were.
    /// Drawn through the CSS Custom Highlight API; answers `false` where the
    /// browser has none, and the ranges are then kept but not drawn.
    pub fn set_marks(&self, marks: Vec<(Locator, Locator)>) -> bool {
        *self.0.marks.borrow_mut() = marks;
        self.0.draw_marks()
    }
}

impl Inner {
    fn position(&self) -> (u32, u32, usize) {
        let s = self.state.borrow();
        (s.page, s.pages, s.spine)
    }

    fn emit(actions: &Actions, a: Action) {
        let f = actions.borrow().clone();
        if let Some(f) = f {
            f(a);
        }
    }

    fn listen(&self) -> Result<(), ViewError> {
        let target: &EventTarget = self.shadow.as_ref();
        let down_x = Rc::new(Cell::new(f64::NAN));
        let swiped = Rc::new(Cell::new(false));

        let (dx, sw) = (down_x.clone(), swiped.clone());
        self.add(target, "pointerdown", move |e| {
            if let Some(p) = e.dyn_ref::<PointerEvent>() {
                dx.set(f64::from(p.client_x()));
                sw.set(false);
            }
        })?;

        let (actions, dx, sw) = (self.actions.clone(), down_x, swiped.clone());
        self.add(target, "pointerup", move |e| {
            let Some(p) = e.dyn_ref::<PointerEvent>() else {
                return;
            };
            // A mouse drag selects text; only touch and pen swipe.
            if p.pointer_type() == "mouse" {
                dx.set(f64::NAN);
                return;
            }
            let moved = f64::from(p.client_x()) - dx.get();
            dx.set(f64::NAN);
            if moved.abs() >= SWIPE_PX {
                sw.set(true);
                Inner::emit(
                    &actions,
                    if moved < 0.0 {
                        Action::Next
                    } else {
                        Action::Prev
                    },
                );
            }
        })?;

        let keys = self.actions.clone();
        self.add(target, "keydown", move |e| {
            let Some(k) = e.dyn_ref::<KeyboardEvent>() else {
                return;
            };
            if k.key() != "Enter" || k.ctrl_key() || k.meta_key() || k.alt_key() || k.shift_key() {
                return;
            }
            let link = e
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|el| el.closest("[data-quire-link]").ok().flatten())
                .and_then(|l| l.get_attribute("data-quire-link"))
                .and_then(|v| v.parse::<Target>().ok());
            if let Some(t) = link {
                e.prevent_default();
                Inner::emit(&keys, Action::Jump(t));
            }
        })?;

        let (actions, host) = (self.actions.clone(), self.host.clone());
        self.add(target, "click", move |e| {
            if swiped.replace(false) {
                return;
            }
            // A click that ends a text selection is not a page tap.
            let selecting = web_sys::window()
                .and_then(|w| w.get_selection().ok().flatten())
                .is_some_and(|s| !s.is_collapsed());
            if selecting {
                return;
            }
            let Some(el) = e.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
                return;
            };
            if let Ok(Some(link)) = el.closest("[data-quire-link]") {
                e.prevent_default();
                if let Some(t) = link
                    .get_attribute("data-quire-link")
                    .and_then(|v| v.parse::<Target>().ok())
                {
                    Inner::emit(&actions, Action::Jump(t));
                }
                return;
            }
            if let Ok(Some(_)) = el.closest("a[href]") {
                return;
            }
            let Some(m) = e.dyn_ref::<MouseEvent>() else {
                return;
            };
            let rect = host.get_bounding_client_rect();
            let x = (f64::from(m.client_x()) - rect.left()) / rect.width().max(1.0);
            if x < 1.0 / 3.0 {
                Inner::emit(&actions, Action::Prev);
            } else if x > 2.0 / 3.0 {
                Inner::emit(&actions, Action::Next);
            }
        })?;
        Ok(())
    }

    fn add(
        &self,
        target: &EventTarget,
        name: &'static str,
        f: impl FnMut(Event) + 'static,
    ) -> Result<(), ViewError> {
        let closure = Closure::<dyn FnMut(Event)>::new(f);
        target.add_event_listener_with_callback(name, closure.as_ref().unchecked_ref())?;
        self.listeners.borrow_mut().push((name, closure));
        Ok(())
    }

    fn observe(&self) -> Result<(), ViewError> {
        let actions = self.actions.clone();
        // Every report counts, the first included: a host shown before that
        // first report arrives gets its size only there. `relayout` ignores
        // a zero-size host and a section still opening.
        let closure = Closure::<dyn FnMut()>::new(move || {
            Inner::emit(&actions, Action::Relayout);
        });
        let observer = ResizeObserver::new(closure.as_ref().unchecked_ref())?;
        observer.observe(&self.host);
        *self.observer.borrow_mut() = Some((observer, closure));
        Ok(())
    }

    fn resource_url(&self, path: &str) -> Option<String> {
        if let Some(hit) = self.blobs.borrow().get(path) {
            return hit.clone();
        }
        let url = self.book.resource(path).ok().and_then(|r| {
            let parts = js_sys::Array::of1(&js_sys::Uint8Array::from(r.bytes.as_slice()));
            let opts = BlobPropertyBag::new();
            opts.set_type(&r.media_type);
            let blob = Blob::new_with_u8_array_sequence_and_options(&parts, &opts).ok()?;
            Url::create_object_url_with_blob(&blob).ok()
        });
        self.blobs.borrow_mut().insert(path.to_owned(), url.clone());
        url
    }

    fn build(&self, section: &quire::Section, spine: usize) -> Result<(), ViewError> {
        self.sheets.set_inner_html("");
        self.strip.set_inner_html("");
        for css in &section.styles {
            let style = self.document.create_element("style")?;
            style.set_text_content(Some(&css.render(&mut |p| self.resource_url(p))));
            self.sheets.append_child(&style)?;
        }
        let marks = self.document.create_element("style")?;
        marks.set_text_content(Some(MARK_CSS));
        self.sheets.append_child(&marks)?;
        let ours = self.document.create_element("style")?;
        ours.set_attribute("data-quire-settings", "")?;
        self.sheets.append_child(&ours)?;

        self.add_fonts(section);

        let mut state = State::default();
        let root = self.element(&section.root, &mut state)?;
        self.strip.append_child(&root)?;
        state.spine = spine;
        state.fixed = section.page;
        *self.state.borrow_mut() = state;
        Ok(())
    }

    /// Builds DOM nodes from the sanitised tree, one text node per text run
    /// in the same order as [`quire::Section::text`], so offsets agree.
    fn element(&self, el: &El, state: &mut State) -> Result<Element, ViewError> {
        let node = self
            .document
            .create_element_ns(Some(el.ns.uri()), &el.name)?;
        for a in &el.attrs {
            let value = match &a.value {
                Value::Text(t) => Some(t.clone()),
                Value::Resource(p) => self.resource_url(p),
                Value::Style(css) => Some(css.render(&mut |p| self.resource_url(p))),
                Value::Link(t) => {
                    // Focusable from script only: a Tab into a later page
                    // would scroll the frame under the column transform.
                    node.set_attribute("tabindex", "-1")?;
                    node.set_attribute("role", "link")?;
                    Some(t.encode())
                }
            };
            if let Some(v) = value {
                node.set_attribute(&a.name, &v)?;
            }
        }
        for c in &el.children {
            match c {
                Content::Text(t) => {
                    let text = self.document.create_text_node(t);
                    let len = t.encode_utf16().count();
                    state.starts.push(state.len);
                    state.lens.push(len);
                    state.len = state.len.saturating_add(len);
                    node.append_child(&text)?;
                    state.nodes.push(text);
                }
                Content::Element(child) => {
                    let child = self.element(child, state)?;
                    node.append_child(&child)?;
                }
            }
        }
        Ok(node)
    }

    /// Adds the section's `@font-face` fonts to the document, once per view.
    /// A font the browser refuses is left out; its text falls back.
    fn add_fonts(&self, section: &quire::Section) {
        let set = self.document.fonts();
        for face in section.styles.iter().flat_map(|c| c.font_faces()) {
            let key = format!(
                "{}\u{0}{}\u{0}{:?}",
                face.family,
                face.sources.join("\u{0}"),
                face.descriptors
            );
            if self.fonts.borrow().contains_key(&key) {
                continue;
            }
            let source = face
                .sources
                .iter()
                .filter_map(|p| self.resource_url(p))
                .map(|u| format!("url(\"{}\")", u.replace(['"', '\\', '\n'], "")))
                .collect::<Vec<_>>()
                .join(", ");
            if source.is_empty() {
                continue;
            }
            let descriptors = FontFaceDescriptors::new();
            for (name, value) in &face.descriptors {
                match name.as_str() {
                    "font-weight" => descriptors.set_weight(value),
                    "font-style" => descriptors.set_style(value),
                    "font-stretch" => descriptors.set_stretch(value),
                    "unicode-range" => descriptors.set_unicode_range(value),
                    _ => {}
                }
            }
            let Ok(font) =
                FontFace::new_with_str_and_descriptors(&face.family, &source, &descriptors)
            else {
                continue;
            };
            if set.add(&font).is_ok() {
                self.fonts.borrow_mut().insert(key, font);
            }
        }
    }

    /// Waits for the fonts the page uses. A font that fails to load is drawn
    /// in the fallback; it must not stop the page.
    async fn load_fonts(&self) {
        let set = self.document.fonts();
        if let Ok(ready) = set.ready() {
            let _ = JsFuture::from(ready).await;
        }
    }

    async fn decode_images(&self) {
        let Ok(list) = self.strip.query_selector_all("img") else {
            return;
        };
        for i in 0..list.length() {
            if let Some(img) = list
                .item(i)
                .and_then(|n| n.dyn_into::<HtmlImageElement>().ok())
            {
                // A broken image is drawn as nothing; it must not stop the page.
                let _ = JsFuture::from(img.decode()).await;
            }
        }
    }

    fn apply_settings(&self) {
        let s = self.settings.borrow();
        let fixed = self.state.borrow().fixed;
        if let Some(page) = fixed {
            // The host, not the frame: the frame takes its size from this
            // stylesheet, which may not have been written yet.
            let frame = (
                f64::from(self.host.client_width()),
                f64::from(self.host.client_height()),
            );
            let page = (f64::from(page.width), f64::from(page.height));
            let css = s.fixed_css(page, Fit::of(page, frame, FIXED_GUTTER_PX));
            if let Ok(Some(el)) = self.sheets.query_selector("[data-quire-settings]") {
                el.set_text_content(Some(&css));
            }
            // One page, never translated: the strip is the page.
            self.state.borrow_mut().columns = Some(Columns {
                width: frame.0.max(1.0),
                gap: 0.0,
            });
            return;
        }
        let width = f64::from(self.frame.client_width()) - 2.0 * s.margin_px;
        let height = f64::from(self.frame.client_height()) - 2.0 * s.margin_px;
        let columns = Columns {
            width: width.max(1.0),
            gap: 2.0 * s.margin_px,
        };
        let css = s.css(columns.width, columns.gap, height.max(1.0));
        if let Ok(Some(el)) = self.sheets.query_selector("[data-quire-settings]") {
            el.set_text_content(Some(&css));
        }
        self.state.borrow_mut().columns = Some(columns);
    }

    fn measure(&self) {
        if self.state.borrow().fixed.is_some() {
            self.state.borrow_mut().pages = 1;
            return;
        }
        let pages = self
            .state
            .borrow()
            .columns
            .map_or(1, |c| c.pages(f64::from(self.strip.scroll_width())));
        self.state.borrow_mut().pages = pages;
    }

    fn has_size(&self) -> bool {
        self.frame.client_width() > 0 && self.frame.client_height() > 0
    }

    /// Shows `page` and sets the reader's place to `anchor`, or to the
    /// page's first character when none is given. In a section with no
    /// text the place is `share` of its pages when given (an open at a
    /// share, a relayout keeping the place), else the page shown (a move).
    fn show(&self, page: u32, anchor: Option<usize>, share: Option<u64>) {
        let (page, offset, turned) = {
            let mut s = self.state.borrow_mut();
            let page = page.min(s.pages.saturating_sub(1));
            let turned = page != s.page;
            s.page = page;
            if s.len == 0 {
                s.page_share = layout::share_after(page, s.pages, share);
            }
            (page, s.columns.map_or(0.0, |c| c.offset(page)), turned)
        };
        let _ = self
            .strip
            .style()
            .set_property("transform", &format!("translateX({offset}px)"));
        let _ = self.strip.set_attribute("data-page", &page.to_string());
        // A link focused on the page left, or moved off it by a relayout,
        // would stay focused off screen; one still shown keeps the focus so
        // the next Up or Down walks on from it.
        if let Some(el) = self
            .shadow
            .active_element()
            .and_then(|a| a.dyn_into::<HtmlElement>().ok())
        {
            if turned || !self.links_shown().contains(&el) {
                let _ = el.blur();
            }
        }
        let anchor = anchor.unwrap_or_else(|| self.first_visible());
        self.state.borrow_mut().anchor = anchor;
    }

    /// Left edge of a range's first non-empty box, from the strip's left
    /// edge (the same with or without the page transform).
    fn x_of(&self, range: &Range) -> Option<f64> {
        let origin = self.strip.get_bounding_client_rect().left();
        let rects = range.get_client_rects()?;
        (0..rects.length())
            .filter_map(|i| rects.item(i))
            .find(|r| r.width() > 0.0 || r.height() > 0.0)
            .map(|r| r.left() - origin)
    }

    fn char_x(&self, node: &Text, at: usize, len: usize) -> Option<f64> {
        if at >= len {
            return None;
        }
        let range = self.document.create_range().ok()?;
        range.set_start(node, u32::try_from(at).ok()?).ok()?;
        range
            .set_end(node, u32::try_from(at.saturating_add(1)).ok()?)
            .ok()?;
        self.x_of(&range)
    }

    fn page_of_offset(&self, offset: usize) -> u32 {
        let s = self.state.borrow();
        let Some(columns) = s.columns else { return 0 };
        let Some((mut i, mut at)) = layout::node_at(&s.starts, &s.lens, offset) else {
            return 0;
        };
        // Collapsed whitespace has no box; the next character that has one
        // is on the same page or the next.
        while let (Some(node), Some(&len)) = (s.nodes.get(i), s.lens.get(i)) {
            while at < len {
                if let Some(x) = self.char_x(node, at, len) {
                    return columns.page_at(x);
                }
                at = at.saturating_add(1);
            }
            i = i.saturating_add(1);
            at = 0;
        }
        s.pages.saturating_sub(1)
    }

    /// The book's links drawn on the page shown, in document order.
    fn links_shown(&self) -> Vec<HtmlElement> {
        let Ok(list) = self.strip.query_selector_all("[data-quire-link]") else {
            return Vec::new();
        };
        let frame = self.frame.get_bounding_client_rect();
        (0..list.length())
            .filter_map(|i| list.item(i)?.dyn_into::<HtmlElement>().ok())
            // A link broken across columns has a box per column; any one
            // on the page shown puts it there.
            .filter(|l| {
                let rects = l.get_client_rects();
                (0..rects.length()).filter_map(|i| rects.item(i)).any(|r| {
                    (r.width() > 0.0 || r.height() > 0.0)
                        && r.left() >= frame.left() - 0.5
                        && r.left() < frame.right()
                })
            })
            .collect()
    }

    fn page_of_fragment(&self, id: &str) -> u32 {
        let s = self.state.borrow();
        let (Some(columns), Some(el)) = (s.columns, self.shadow.get_element_by_id(id)) else {
            return 0;
        };
        let origin = self.strip.get_bounding_client_rect().left();
        columns.page_at(el.get_bounding_client_rect().left() - origin)
    }

    fn first_visible(&self) -> usize {
        let s = self.state.borrow();
        let Some(columns) = s.columns else { return 0 };
        let lo = f64::from(s.page) * columns.stride();
        let on_page_or_later = |x: f64| x >= lo - 0.5;
        for (i, node) in s.nodes.iter().enumerate() {
            let (Some(&start), Some(&len)) = (s.starts.get(i), s.lens.get(i)) else {
                break;
            };
            if len == 0 {
                continue;
            }
            // Does this node reach this page? Its last character's box says.
            let last = (0..len).rev().find_map(|k| self.char_x(node, k, len));
            if !last.is_some_and(on_page_or_later) {
                continue;
            }
            let k = layout::first_true(len, |k| {
                self.char_x(node, k, len).is_some_and(on_page_or_later)
            });
            return start.saturating_add(k);
        }
        s.len
    }
}

/// The document's highlight registry (`CSS.highlights`), where the browser
/// has one.
fn highlight_registry() -> Option<JsValue> {
    let css = js_sys::Reflect::get(&js_sys::global(), &JsValue::from_str("CSS")).ok()?;
    let registry = js_sys::Reflect::get(&css, &JsValue::from_str("highlights")).ok()?;
    (!registry.is_undefined() && !registry.is_null()).then_some(registry)
}

/// Calls `target.name(args...)`.
fn call_method(target: &JsValue, name: &str, args: &js_sys::Array) -> Option<JsValue> {
    let f = js_sys::Reflect::get(target, &JsValue::from_str(name))
        .ok()?
        .dyn_into::<js_sys::Function>()
        .ok()?;
    js_sys::Reflect::apply(&f, target, args).ok()
}

/// A range's ends, from a `StaticRange` or `Range`.
fn range_ends(range: &JsValue) -> Option<(web_sys::Node, u32, web_sys::Node, u32)> {
    let get = |name: &str| js_sys::Reflect::get(range, &JsValue::from_str(name)).ok();
    let node = |name: &str| get(name)?.dyn_into::<web_sys::Node>().ok();
    let offset = |name: &str| {
        let v = get(name)?.as_f64()?;
        (v.is_finite() && v >= 0.0 && v <= f64::from(u32::MAX)).then_some(v as u32)
    };
    Some((
        node("startContainer")?,
        offset("startOffset")?,
        node("endContainer")?,
        offset("endOffset")?,
    ))
}

impl Inner {
    /// The selection's ends inside this view's shadow root. Browsers differ:
    /// `Selection.getComposedRanges` (with a dictionary, or with the roots
    /// as arguments in older Safari), Chromium's `ShadowRoot.getSelection`,
    /// else the window's own range, which Firefox keeps inside the tree.
    fn selected_ends(&self) -> Option<(web_sys::Node, u32, web_sys::Node, u32)> {
        let window = web_sys::window()?;
        let selection = window.get_selection().ok().flatten();
        let roots = js_sys::Array::of1(&self.shadow);
        if let Some(selection) = &selection {
            let options = js_sys::Object::new();
            let _ = js_sys::Reflect::set(&options, &JsValue::from_str("shadowRoots"), &roots);
            let composed = call_method(
                selection,
                "getComposedRanges",
                &js_sys::Array::of1(&options),
            )
            .or_else(|| call_method(selection, "getComposedRanges", &roots));
            if let Some(first) = composed
                .and_then(|r| r.dyn_into::<js_sys::Array>().ok())
                .map(|list| list.get(0))
                .filter(|r| !r.is_undefined())
            {
                return range_ends(&first);
            }
        }
        let own = call_method(&self.shadow, "getSelection", &js_sys::Array::new())
            .and_then(|s| s.dyn_into::<web_sys::Selection>().ok())
            .or(selection)?;
        if own.range_count() == 0 {
            return None;
        }
        range_ends(&own.get_range_at(0).ok()?.into())
    }

    /// The section offset of a DOM point inside the strip: the length of the
    /// text before it, which counts the same text nodes the offsets do.
    fn offset_of(&self, node: &web_sys::Node, at: u32) -> Option<u32> {
        let strip: &web_sys::Node = self.strip.as_ref();
        if !strip.contains(Some(node)) {
            return None;
        }
        let range = self.document.create_range().ok()?;
        range.set_start(strip, 0).ok()?;
        range.set_end(node, at).ok()?;
        Some(range.to_string().length())
    }

    fn selection(&self) -> Option<Selected> {
        let (start_node, start_at, end_node, end_at) = self.selected_ends()?;
        let start = self.offset_of(&start_node, start_at)?;
        let end = self.offset_of(&end_node, end_at)?;
        if end <= start {
            return None;
        }
        let range = self.document.create_range().ok()?;
        range.set_start(&start_node, start_at).ok()?;
        range.set_end(&end_node, end_at).ok()?;
        let text = String::from(range.to_string());
        let spine = u32::try_from(self.state.borrow().spine).unwrap_or(u32::MAX);
        Some(Selected {
            start: Locator {
                spine,
                offset: start,
            },
            end: Locator { spine, offset: end },
            text,
        })
    }

    /// A DOM range over section offsets `from..to` of the section shown.
    fn range_over(&self, from: usize, to: usize) -> Option<Range> {
        let s = self.state.borrow();
        let (i, at) = layout::node_at(&s.starts, &s.lens, from)?;
        let (j, end) = layout::node_at(&s.starts, &s.lens, to)?;
        let range = self.document.create_range().ok()?;
        range
            .set_start(s.nodes.get(i)?, u32::try_from(at).ok()?)
            .ok()?;
        range
            .set_end(s.nodes.get(j)?, u32::try_from(end).ok()?)
            .ok()?;
        Some(range)
    }

    /// Puts the marks that reach the section shown in the registry; `false`
    /// when the browser has no registry.
    fn draw_marks(&self) -> bool {
        if self.torn.get() {
            return false;
        }
        let Some(registry) = highlight_registry() else {
            return false;
        };
        let (spine, len) = {
            let s = self.state.borrow();
            (u32::try_from(s.spine).unwrap_or(u32::MAX), s.len)
        };
        let ranges = js_sys::Array::new();
        for (from, to) in self.marks.borrow().iter() {
            if from.spine > spine || to.spine < spine {
                continue;
            }
            let start = if from.spine == spine {
                from.offset as usize
            } else {
                0
            };
            let end = if to.spine == spine {
                to.offset as usize
            } else {
                len
            };
            if end <= start {
                continue;
            }
            if let Some(r) = self.range_over(start, end.min(len)) {
                ranges.push(&r);
            }
        }
        if ranges.length() == 0 {
            self.drop_highlight();
            return true;
        }
        let Some(highlight) =
            js_sys::Reflect::get(&js_sys::global(), &JsValue::from_str("Highlight"))
                .ok()
                .and_then(|c| c.dyn_into::<js_sys::Function>().ok())
                .and_then(|c| js_sys::Reflect::construct(&c, &ranges).ok())
        else {
            return false;
        };
        let entry = js_sys::Array::of2(&JsValue::from_str(MARK_NAME), &highlight);
        let set = call_method(&registry, "set", &entry).is_some();
        if set {
            *self.highlight.borrow_mut() = Some(highlight);
        }
        set
    }

    /// Takes this view's highlight out of the registry, unless a later view
    /// has put its own there since.
    fn drop_highlight(&self) {
        let Some(ours) = self.highlight.borrow_mut().take() else {
            return;
        };
        let Some(registry) = highlight_registry() else {
            return;
        };
        let name = js_sys::Array::of1(&JsValue::from_str(MARK_NAME));
        if call_method(&registry, "get", &name).is_some_and(|held| js_sys::Object::is(&held, &ours))
        {
            let _ = call_method(&registry, "delete", &name);
        }
    }

    fn teardown(&self) {
        if self.torn.replace(true) {
            return;
        }
        *self.actions.borrow_mut() = None;
        self.drop_highlight();
        let target: &EventTarget = self.shadow.as_ref();
        for (name, closure) in self.listeners.borrow_mut().drain(..) {
            let _ =
                target.remove_event_listener_with_callback(name, closure.as_ref().unchecked_ref());
        }
        if let Some((observer, _)) = self.observer.borrow_mut().take() {
            observer.disconnect();
        }
        let set = self.document.fonts();
        for (_, font) in self.fonts.borrow_mut().drain() {
            set.delete(&font);
        }
        for url in self.blobs.borrow_mut().drain().filter_map(|(_, u)| u) {
            let _ = Url::revoke_object_url(&url);
        }
        // Only this view's own nodes: a newer view may share the shadow root.
        self.sheets.remove();
        self.frame.remove();
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.teardown();
    }
}

fn div(document: &Document, class: &str) -> Result<HtmlElement, ViewError> {
    let el = document.create_element("div")?;
    el.set_class_name(class);
    el.dyn_into::<HtmlElement>()
        .map_err(|_| ViewError::Js("div is not an HtmlElement".into()))
}
