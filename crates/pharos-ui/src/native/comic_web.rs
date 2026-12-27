//! A comic as pictures (spec 051 FR-501): the server answers a CBZ of page
//! pictures fitted to a fixed box (`reader::comic_href`); this opens it in the
//! browser, one page at a time as an `<img>` from an object URL. Rules (page
//! order, turns, the place saved) are in `reader.rs`.
//!
//! Cost model, for TVs and weak devices: the archive's bytes are held once
//! (its members are stored, so a page is a copy of its slice), a page's
//! object URL exists only while it is the shown or the next page, and no
//! timer runs while reading.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::{Cursor, Read as _};
use std::rc::{Rc, Weak};

use pharos_client::api::ItemRef;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast as _, JsValue};

use super::platform;
use super::reader::{
    comic_page_mime, comic_page_order, comic_page_settled, prerender_index, turn_to, HostScroll,
    PdfFit,
};

/// A resize lays the page out again only once the window has been still this
/// long.
const RESIZE_SETTLE_MS: u32 = 150;

fn describe(e: &JsValue) -> String {
    e.as_string()
        .or_else(|| {
            e.dyn_ref::<js_sys::Error>()
                .map(|e| String::from(e.message()))
        })
        .unwrap_or_else(|| format!("{e:?}"))
}

/// An open comic on screen. Dropping it releases the page URLs.
pub struct ComicView {
    id: ItemRef,
    archive: RefCell<zip::ZipArchive<Cursor<Vec<u8>>>>,
    /// Archive member indexes in reading order.
    pages: Vec<usize>,
    host: web_sys::HtmlElement,
    img: web_sys::HtmlImageElement,
    /// Object URLs held, by page: the shown page and the next.
    urls: RefCell<HashMap<usize, String>>,
    index: Cell<usize>,
    fit: Cell<PdfFit>,
    /// Bumped by every resize and turn, so a delayed task can tell it is stale.
    generation: Cell<u64>,
    resize: RefCell<Option<Closure<dyn FnMut()>>>,
    /// Bumped by every turn and jump (not by a resize), so a picture's
    /// load can tell whether the turn that asked for it is still current.
    turn: Cell<u64>,
    /// The turn that asked for the page being loaded to be shown from its
    /// foot (going back at fit-width), if any.
    land_at_foot: Cell<Option<u64>>,
    loaded: RefCell<Option<Closure<dyn FnMut()>>>,
    /// The picture could not be decoded: its page says so in its place.
    failed: RefCell<Option<Closure<dyn FnMut()>>>,
}

impl ComicView {
    /// Opens the comic from `bytes` (the pictures CBZ) and shows page `index`
    /// (held inside the book).
    pub fn open(
        host: web_sys::HtmlElement,
        bytes: &js_sys::Uint8Array,
        index: usize,
        fit: PdfFit,
        id: ItemRef,
    ) -> Result<Rc<Self>, String> {
        let began = platform::now_ms();
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes.to_vec()))
            .map_err(|e| format!("The comic cannot be read: {e}"))?;
        let names: Vec<String> = (0..archive.len())
            .map(|i| {
                archive
                    .by_index_raw(i)
                    .ok()
                    .and_then(|f| f.name().ok().map(|n| n.into_owned()))
                    .unwrap_or_default()
            })
            .collect();
        let pages = comic_page_order(&names);
        if pages.is_empty() {
            return Err("The comic has no pages.".to_owned());
        }
        let count = pages.len();
        let document = host.owner_document().ok_or("The reader has no document.")?;
        let img = document
            .create_element("img")
            .map_err(|e| describe(&e))?
            .dyn_into::<web_sys::HtmlImageElement>()
            .map_err(|_| "not an image element".to_owned())?;
        img.set_alt("");
        let _ = img.set_attribute("draggable", "false");
        host.set_text_content(None);
        host.append_child(&img).map_err(|e| describe(&e))?;
        let view = Rc::new(Self {
            id,
            archive: RefCell::new(archive),
            pages,
            host,
            img,
            urls: RefCell::new(HashMap::new()),
            index: Cell::new(index.min(count.saturating_sub(1))),
            fit: Cell::new(fit),
            generation: Cell::new(0),
            resize: RefCell::new(None),
            turn: Cell::new(0),
            land_at_foot: Cell::new(None),
            loaded: RefCell::new(None),
            failed: RefCell::new(None),
        });
        view.listen_for_load();
        view.show(view.index.get())?;
        view.listen_for_resize();
        platform::info(&format!(
            "pharos: reader comic opened item={id} pages={count} members={} ms={:.0}",
            names.len(),
            platform::now_ms() - began
        ));
        Ok(view)
    }

    pub fn index(&self) -> usize {
        self.index.get()
    }

    pub fn count(&self) -> usize {
        self.pages.len()
    }

    pub fn fit(&self) -> PdfFit {
        self.fit.get()
    }

    /// Where the host is scrolled now.
    pub fn host_scroll(&self) -> HostScroll {
        HostScroll {
            top: f64::from(self.host.scroll_top()),
            client_height: f64::from(self.host.client_height()),
            scroll_height: f64::from(self.host.scroll_height()),
        }
    }

    /// Scrolls the host by `dy` CSS px.
    pub fn scroll_by(&self, dy: f64) {
        self.host
            .set_scroll_top(self.host.scroll_top() + dy.round() as i32);
    }

    pub fn set_fit(self: &Rc<Self>, fit: PdfFit) {
        if self.fit.replace(fit) != fit {
            self.relayout();
        }
    }

    /// Shows the next or previous page. `Ok(false)` at either end of the
    /// book, `Ok(true)` once the page is shown.
    pub fn turn(self: &Rc<Self>, forward: bool) -> Result<bool, String> {
        let Some(to) = turn_to(self.index.get(), self.count(), forward) else {
            return Ok(false);
        };
        self.generation.set(self.generation.get().wrapping_add(1));
        let turn = self.turn.get().wrapping_add(1);
        self.turn.set(turn);
        self.show(to)?;
        self.index.set(to);
        // Going back lands at the foot of a tall page, where the reader left
        // it; going forward starts at the head. The new picture has no
        // height until it has loaded, so the foot is set then, and only if
        // no later turn has come in between.
        self.land_at_foot
            .set((!forward && self.fit.get() == PdfFit::Width).then_some(turn));
        self.host.set_scroll_top(0);
        Ok(true)
    }

    /// Shows page `to` (from 0, held inside the book) at its head. `Ok(false)`
    /// when it is already shown.
    pub fn go_to(self: &Rc<Self>, to: usize) -> Result<bool, String> {
        let to = to.min(self.count().saturating_sub(1));
        if to == self.index.get() {
            return Ok(false);
        }
        self.generation.set(self.generation.get().wrapping_add(1));
        self.show(to)?;
        self.turn.set(self.turn.get().wrapping_add(1));
        self.index.set(to);
        self.land_at_foot.set(None);
        self.host.set_scroll_top(0);
        Ok(true)
    }

    /// Lays the current page out again, for a new window size or fit.
    pub fn relayout(self: &Rc<Self>) {
        self.layout();
    }

    /// Sizes the picture to the host: the whole page inside it, or the
    /// host's width with the page's height following (the host scrolls).
    /// The auto margins centre it without clipping its top when it is taller.
    fn layout(&self) {
        let style = self.img.style();
        let width = f64::from(self.host.client_width());
        let _ = style.set_property("flex", "none");
        let _ = style.set_property("display", "block");
        let _ = style.set_property("margin", "auto");
        let _ = style.set_property("background", "#fff");
        let _ = style.set_property("width", &format!("{width}px"));
        match self.fit.get() {
            PdfFit::Page => {
                let height = f64::from(self.host.client_height());
                let _ = style.set_property("height", &format!("{height}px"));
                let _ = style.set_property("object-fit", "contain");
            }
            PdfFit::Width => {
                let _ = style.set_property("height", "auto");
                let _ = style.set_property("object-fit", "fill");
            }
        }
    }

    /// The object URL of page `page`, made from its member when it has none.
    fn url_of(&self, page: usize) -> Result<String, String> {
        if let Some(url) = self.urls.borrow().get(&page) {
            return Ok(url.clone());
        }
        let member = *self
            .pages
            .get(page)
            .ok_or_else(|| format!("Page {} is not in the comic.", page.saturating_add(1)))?;
        let mut data = Vec::new();
        let mime = {
            let mut archive = self.archive.borrow_mut();
            let mut file = archive
                .by_index(member)
                .map_err(|e| format!("Page {} cannot be read: {e}", page.saturating_add(1)))?;
            let mime = file
                .name()
                .ok()
                .and_then(|n| comic_page_mime(&n))
                .unwrap_or("image/png");
            file.read_to_end(&mut data)
                .map_err(|e| format!("Page {} cannot be read: {e}", page.saturating_add(1)))?;
            mime
        };
        let parts = js_sys::Array::of1(&js_sys::Uint8Array::from(data.as_slice()));
        let options = web_sys::BlobPropertyBag::new();
        options.set_type(mime);
        let blob = web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &options)
            .map_err(|e| describe(&e))?;
        let url = web_sys::Url::create_object_url_with_blob(&blob).map_err(|e| describe(&e))?;
        web_sys::console::debug_1(
            &format!(
                "pharos: reader comic page item={} page={} bytes={}",
                self.id,
                page.saturating_add(1),
                data.len()
            )
            .into(),
        );
        self.urls.borrow_mut().insert(page, url.clone());
        Ok(url)
    }

    /// Puts page `to` on screen and keeps only it and the next page's URL, so
    /// memory stays bounded however far the reader goes.
    fn show(&self, to: usize) -> Result<(), String> {
        let url = self.url_of(to)?;
        self.img.set_src(&url);
        self.layout();
        let next = prerender_index(to, self.count());
        if let Some(next) = next {
            // The spare page is made now so the next turn does not wait on
            // the archive; a failure is the turn's to report.
            if let Err(e) = self.url_of(next) {
                platform::warn(&format!(
                    "pharos: reader comic prerender failed item={} error={e}",
                    self.id
                ));
            }
        }
        self.urls.borrow_mut().retain(|page, held| {
            let keep = *page == to || Some(*page) == next;
            if !keep {
                let _ = web_sys::Url::revoke_object_url(held);
            }
            keep
        });
        Ok(())
    }

    /// The shown picture has loaded (`decoded`) or failed to: lands at its
    /// foot when asked, or says in its place that it cannot be shown. Either
    /// way the landing asked for is done with.
    fn settled(&self, decoded: bool) {
        let page = self.index.get();
        let Some((to_foot, alt)) = comic_page_settled(
            page,
            self.land_at_foot.get(),
            self.turn.get(),
            self.img.complete(),
            decoded,
        ) else {
            // An earlier picture's event: the current one is still loading.
            return;
        };
        self.land_at_foot.set(None);
        self.img.set_alt(&alt);
        if to_foot {
            self.host.set_scroll_top(self.host.scroll_height());
        }
        if !decoded {
            platform::warn(&format!(
                "pharos: reader comic page_undecodable item={} page={} of={}",
                self.id,
                page.saturating_add(1),
                self.count()
            ));
        }
    }

    fn listen_for_load(self: &Rc<Self>) {
        let weak: Weak<Self> = Rc::downgrade(self);
        let on_load = Closure::<dyn FnMut()>::new(move || {
            if let Some(view) = weak.upgrade() {
                view.settled(true);
            }
        });
        self.img.set_onload(Some(on_load.as_ref().unchecked_ref()));
        *self.loaded.borrow_mut() = Some(on_load);
        let weak: Weak<Self> = Rc::downgrade(self);
        let on_error = Closure::<dyn FnMut()>::new(move || {
            if let Some(view) = weak.upgrade() {
                view.settled(false);
            }
        });
        self.img
            .set_onerror(Some(on_error.as_ref().unchecked_ref()));
        *self.failed.borrow_mut() = Some(on_error);
    }

    fn listen_for_resize(self: &Rc<Self>) {
        let weak: Weak<Self> = Rc::downgrade(self);
        let on_resize = Closure::<dyn FnMut()>::new(move || {
            let Some(view) = weak.upgrade() else {
                return;
            };
            let at = view.generation.get().wrapping_add(1);
            view.generation.set(at);
            platform::spawn_detached(async move {
                platform::sleep_ms(RESIZE_SETTLE_MS).await;
                if view.generation.get() == at {
                    view.relayout();
                }
            });
        });
        if let Some(window) = web_sys::window() {
            let _ = window
                .add_event_listener_with_callback("resize", on_resize.as_ref().unchecked_ref());
        }
        *self.resize.borrow_mut() = Some(on_resize);
    }

    fn release_urls(&self) {
        for (_, url) in self.urls.borrow_mut().drain() {
            let _ = web_sys::Url::revoke_object_url(&url);
        }
    }

    /// Releases the page URLs and empties the host.
    pub fn unmount(&self) {
        if let (Some(window), Some(on_resize)) =
            (web_sys::window(), self.resize.borrow_mut().take())
        {
            let _ = window
                .remove_event_listener_with_callback("resize", on_resize.as_ref().unchecked_ref());
        }
        self.generation.set(self.generation.get().wrapping_add(1));
        self.img.set_onload(None);
        self.img.set_onerror(None);
        self.loaded.borrow_mut().take();
        self.failed.borrow_mut().take();
        self.release_urls();
        self.host.set_text_content(None);
    }
}

impl Drop for ComicView {
    fn drop(&mut self) {
        // The handlers die with the view: the element must not call them.
        self.img.set_onload(None);
        self.img.set_onerror(None);
        self.release_urls();
    }
}
