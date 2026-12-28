//! The book reader's rules (spec 023): its settings and how they are kept,
//! the size cap on weak devices, when a position is saved, what each key
//! does and how progress reads. No I/O; `reader_web.rs` draws it.

use std::collections::BTreeMap;

use pharos_client::api::{Book, BookFormat, ItemRef, ReadPosition};
use pharos_client::ClientError;
use quire::{page_progress, Locator, PageLocator, TocEntry};
use serde::{Deserialize, Serialize};

use super::playback::DeviceClass;

/// Where the settings are kept on this device (spec 023 US2).
pub const SETTINGS_KEY: &str = "pharos.reader.settings";

/// The largest book a TV, headset or phone opens. The whole book is read
/// into wasm memory, which never shrinks, and a TV has about 2 GB for the
/// browser and everything else.
pub const WEAK_DEVICE_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// A position is saved at most this often while reading (FR-006).
pub const SAVE_EVERY_MS: f64 = 5_000.0;

/// The font sizes the steps move through, in px.
pub const FONT_SIZES: [u32; 9] = [14, 16, 18, 20, 22, 26, 30, 36, 44];
/// Unitless line heights, times ten.
pub const LINE_HEIGHTS: [u32; 4] = [13, 15, 17, 20];
/// Space around the text, in px.
pub const MARGINS: [u32; 4] = [12, 40, 72, 120];

/// A PDF page's backing store is drawn at the device's pixel ratio up to
/// this much. Beyond it the extra pixels cost render time and memory on a
/// headset or TV for detail the eye cannot use at reading distance.
pub const PDF_MAX_PIXEL_RATIO: f64 = 2.0;

/// The longest side, in pixels, of a PDF page's backing store. A 4096 px
/// canvas is the largest a weak GPU is sure to take, and the render time
/// grows with the pixels.
pub const PDF_MAX_SIDE_PX: u32 = 4096;

/// A swipe shorter than this, in px, is a tap (quire-web's value, so a PDF
/// and an EPUB feel alike).
pub const SWIPE_PX: f64 = 40.0;

/// A fraction at or past which the book counts as finished.
const FINISHED: f64 = 0.99;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Typeface {
    #[default]
    Book,
    Serif,
    Sans,
}

impl Typeface {
    pub const ALL: [Typeface; 3] = [Typeface::Book, Typeface::Serif, Typeface::Sans];

    pub fn label(self) -> &'static str {
        match self {
            Typeface::Book => "Book",
            Typeface::Serif => "Serif",
            Typeface::Sans => "Sans",
        }
    }
}

/// How a PDF page sits in the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PdfFit {
    /// The whole page is visible.
    #[default]
    Page,
    /// The page is as wide as the window, and scrolls up and down.
    Width,
}

impl PdfFit {
    pub fn label(self) -> &'static str {
        match self {
            PdfFit::Page => "Fit page",
            PdfFit::Width => "Fit width",
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            PdfFit::Page => PdfFit::Width,
            PdfFit::Width => PdfFit::Page,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageTheme {
    /// The pharos theme's own colours.
    #[default]
    Pharos,
    Paper,
    Sepia,
    Night,
}

impl PageTheme {
    pub const ALL: [PageTheme; 4] = [
        PageTheme::Pharos,
        PageTheme::Paper,
        PageTheme::Sepia,
        PageTheme::Night,
    ];

    pub fn label(self) -> &'static str {
        match self {
            PageTheme::Pharos => "Pharos",
            PageTheme::Paper => "Paper",
            PageTheme::Sepia => "Sepia",
            PageTheme::Night => "Night",
        }
    }
}

/// The reader's own settings, kept per device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReaderSettings {
    pub font_px: u32,
    /// Line height times ten (15 is 1.5).
    pub line_height_x10: u32,
    pub margin_px: u32,
    pub typeface: Typeface,
    pub theme: PageTheme,
    pub pdf_fit: PdfFit,
}

impl Default for ReaderSettings {
    fn default() -> Self {
        Self {
            font_px: 18,
            line_height_x10: 15,
            margin_px: 40,
            typeface: Typeface::Book,
            theme: PageTheme::Pharos,
            pdf_fit: PdfFit::Page,
        }
    }
}

/// The step of `steps` nearest to `value`.
fn snap(steps: &[u32], value: u32) -> u32 {
    steps
        .iter()
        .copied()
        .min_by_key(|s| s.abs_diff(value))
        .unwrap_or(value)
}

/// The step `by` places from the one nearest `value`, held at either end.
fn step(steps: &[u32], value: u32, by: isize) -> u32 {
    let at = steps
        .iter()
        .position(|s| *s == snap(steps, value))
        .unwrap_or(0);
    let to = at
        .saturating_add_signed(by)
        .min(steps.len().saturating_sub(1));
    steps.get(to).copied().unwrap_or(value)
}

impl ReaderSettings {
    /// The settings stored as `text`; anything unreadable is the defaults,
    /// and numbers off the steps move to the nearest one.
    pub fn parse(text: &str) -> Self {
        let mut s: Self = serde_json::from_str(text).unwrap_or_default();
        s.font_px = snap(&FONT_SIZES, s.font_px);
        s.line_height_x10 = snap(&LINE_HEIGHTS, s.line_height_x10);
        s.margin_px = snap(&MARGINS, s.margin_px);
        s
    }

    /// The text to keep.
    pub fn to_text(self) -> String {
        serde_json::to_string(&self).unwrap_or_default()
    }

    /// One font step larger (`by` 1) or smaller (-1).
    pub fn font_step(self, by: isize) -> Self {
        Self {
            font_px: step(&FONT_SIZES, self.font_px, by),
            ..self
        }
    }

    pub fn can_step_font(self, by: isize) -> bool {
        step(&FONT_SIZES, self.font_px, by) != self.font_px
    }

    pub fn line_height(self) -> f64 {
        f64::from(self.line_height_x10) / 10.0
    }
}

/// A name for a margin step.
pub fn margin_label(px: u32) -> &'static str {
    match px {
        0..=20 => "None",
        21..=50 => "Narrow",
        51..=90 => "Medium",
        _ => "Wide",
    }
}

/// Whether a save of the open place says anything new. Only a reader who
/// has turned a page is somewhere the server may not have; an unmoved one
/// would send the place they opened at under the time of opening, which
/// could replace a newer place read on another device (spec 036 US4).
pub fn save_is_news(turned: bool) -> bool {
    turned
}

/// What the save gate compares: a place and how far through it is, so
/// reaching the end of the book is sent even from a place already saved.
pub fn save_key(locator: &str, fraction: f32) -> String {
    format!("{locator}@{fraction:.3}")
}

/// Whether the page is a weak device (a TV, a headset or a phone), whose
/// memory a whole book can fill.
pub fn weak_device(class: DeviceClass, user_agent: &str) -> bool {
    class != DeviceClass::Desktop
        || user_agent.contains("OculusBrowser")
        || user_agent.contains("Quest")
}

/// The largest book this device opens; `None` is no cap.
pub fn size_cap(class: DeviceClass, user_agent: &str) -> Option<u64> {
    weak_device(class, user_agent).then_some(WEAK_DEVICE_MAX_BYTES)
}

/// What the book's size allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeVerdict {
    Open,
    /// No `Content-Length` came back, so the size is unknown. Opened and
    /// logged rather than refused: a proxy that compresses drops the header,
    /// and refusing would lock every book out of that device.
    OpenUnknown,
    TooBig {
        bytes: u64,
        cap: u64,
    },
}

pub fn check_size(content_length: Option<u64>, cap: Option<u64>) -> SizeVerdict {
    match (content_length, cap) {
        (_, None) => SizeVerdict::Open,
        (None, Some(_)) => SizeVerdict::OpenUnknown,
        (Some(bytes), Some(cap)) if bytes > cap => SizeVerdict::TooBig { bytes, cap },
        (Some(_), Some(_)) => SizeVerdict::Open,
    }
}

/// The line shown when a book is over the cap.
pub fn too_big_message(bytes: u64, cap: u64) -> String {
    format!(
        "This book is {} MB, more than the {} MB this device can open here. Download it to read elsewhere.",
        mb(bytes),
        mb(cap)
    )
}

fn mb(bytes: u64) -> u64 {
    bytes.div_ceil(1024 * 1024)
}

/// When a position is sent to the server.
#[derive(Debug, Clone, Default)]
pub struct SaveGate {
    last_sent_at: Option<f64>,
    last_sent: Option<String>,
}

impl SaveGate {
    /// Whether to send `locator` now. A forced save (the reader leaving, the
    /// page hidden) goes unless the server already has this place; a
    /// passing one also waits [`SAVE_EVERY_MS`] after the last. Between
    /// those there is no timer: the next page turn asks again, so a reader
    /// who stops loses at most the time since their last save.
    pub fn due(&self, locator: &str, now_ms: f64, forced: bool) -> bool {
        if self.last_sent.as_deref() == Some(locator) {
            return false;
        }
        forced
            || self
                .last_sent_at
                .is_none_or(|at| now_ms - at >= SAVE_EVERY_MS)
    }

    pub fn sent(&mut self, locator: &str, now_ms: f64) {
        self.last_sent_at = Some(now_ms);
        self.last_sent = Some(locator.to_owned());
    }
}

/// Where saves the server has not answered are kept on this device (spec 036
/// FR-001): a map of item id to the newest one for that book.
pub const PENDING_KEY: &str = "pharos.reader.pending";

/// The wait before the first retry of a queued save, doubling each time.
pub const RETRY_FIRST_MS: u32 = 2_000;

/// The longest wait between retries: a tunnel is minutes, and a retry is one
/// small call.
pub const RETRY_MAX_MS: u32 = 60_000;

/// Books kept in the queue; the oldest reading goes first. Bounds what
/// `localStorage` holds if a device stays offline across many books.
pub const PENDING_MAX_ENTRIES: usize = 50;

/// The wait before retry number `attempt` (0 is the first retry).
pub fn retry_delay_ms(attempt: u32) -> u32 {
    let factor = 1u32.checked_shl(attempt).unwrap_or(u32::MAX);
    RETRY_FIRST_MS.saturating_mul(factor).min(RETRY_MAX_MS)
}

/// Whether a failed save is worth keeping to send again: the connection
/// failed, the server was unavailable or rate limiting, or the session needs
/// signing in again (the entry is held and sent after sign-in). Only a
/// refusal (invalid, not found, not permitted) would fail the same way
/// every time.
pub fn retryable(error: &ClientError) -> bool {
    match error {
        ClientError::Rpc(_) => !error.is_unimplemented(),
        ClientError::Api { kind, .. } => retryable_kind(kind),
    }
}

/// [`retryable`] for a server `Error.kind`.
pub fn retryable_kind(kind: &str) -> bool {
    matches!(kind, "unavailable" | "limit" | "revoked")
}

/// A place in a book and when the reader got there.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingSave {
    pub locator: String,
    pub fraction: f32,
    /// Unix milliseconds on this device's clock: when the page was read.
    pub read_at_ms: i64,
}

/// The saves waiting for the server, one per book.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PendingSaves(BTreeMap<String, PendingSave>);

impl PendingSaves {
    /// The queue as kept; unreadable text is an empty queue (a lost queue
    /// costs a position, a crash costs the reader).
    pub fn parse(text: &str) -> Self {
        Self::parse_counting(text).0
    }

    /// [`PendingSaves::parse`], also answering how many entries were dropped
    /// because their key is not an item id (corrupt storage): they could
    /// never be sent and would keep the retry loop and the note alive.
    pub fn parse_counting(text: &str) -> (Self, usize) {
        let all: BTreeMap<String, PendingSave> = serde_json::from_str(text).unwrap_or_default();
        let total = all.len();
        let kept: BTreeMap<String, PendingSave> = all
            .into_iter()
            .filter(|(k, _)| k.parse::<ItemRef>().is_ok())
            .collect();
        let dropped = total.saturating_sub(kept.len());
        (Self(kept), dropped)
    }

    pub fn to_text(&self) -> String {
        serde_json::to_string(&self.0).unwrap_or_default()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn contains(&self, id: ItemRef) -> bool {
        self.0.contains_key(&id.to_string())
    }

    /// Keeps `save` for `id` unless one read later is already queued for it.
    /// Over [`PENDING_MAX_ENTRIES`] the book read longest ago is dropped.
    pub fn queue(&mut self, id: ItemRef, save: PendingSave) {
        let key = id.to_string();
        if self
            .0
            .get(&key)
            .is_some_and(|k| k.read_at_ms > save.read_at_ms)
        {
            return;
        }
        self.0.insert(key, save);
        while self.0.len() > PENDING_MAX_ENTRIES {
            let oldest = self
                .0
                .iter()
                .min_by_key(|(_, v)| v.read_at_ms)
                .map(|(k, _)| k.clone());
            match oldest {
                Some(k) => self.0.remove(&k),
                None => break,
            };
        }
    }

    /// Forgets the save for `id` once the server has answered it, unless a
    /// different one was queued meanwhile. Answers whether it was removed.
    pub fn answered(&mut self, id: ItemRef, sent: &PendingSave) -> bool {
        let key = id.to_string();
        if self.0.get(&key) == Some(sent) {
            self.0.remove(&key);
            return true;
        }
        false
    }

    /// Every save to send, oldest reading first; entries whose key is not an
    /// item id are dropped.
    pub fn entries(&self) -> Vec<(ItemRef, PendingSave)> {
        let mut all: Vec<_> = self
            .0
            .iter()
            .filter_map(|(k, v)| Some((k.parse::<ItemRef>().ok()?, v.clone())))
            .collect();
        all.sort_by_key(|(_, v)| v.read_at_ms);
        all
    }
}

/// The note shown while a save waits for the connection.
pub const OFFLINE_NOTE: &str = "Offline \u{b7} your place is saved on this device";

/// What a page-turn key asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAction {
    Next,
    Prev,
    /// Escape: close the open panel, else leave.
    Escape,
}

/// What a key press came from, as far as the reader cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyTarget {
    /// The page, or nothing in particular.
    Page,
    /// A button or link, which takes Space (and Enter) to activate itself.
    Control,
    /// A text field or select, which takes every key for itself.
    Field,
}

/// A key press and its modifiers.
#[derive(Debug, Clone, Copy)]
pub struct KeyPress<'a> {
    pub key: &'a str,
    pub ctrl: bool,
    pub meta: bool,
    pub alt: bool,
    pub shift: bool,
    pub target: KeyTarget,
}

/// The reader's meaning of a press. Ctrl, Cmd and Alt presses are the
/// browser's (Alt+Arrow is back and forward), and a control keeps the keys
/// that activate it so the toolbar works from the keyboard.
pub fn key_action(press: KeyPress<'_>) -> Option<KeyAction> {
    if press.ctrl || press.meta || press.alt || press.target == KeyTarget::Field {
        return None;
    }
    match press.key {
        "ArrowRight" | "PageDown" => Some(KeyAction::Next),
        "ArrowLeft" | "PageUp" => Some(KeyAction::Prev),
        " " if press.target == KeyTarget::Control => None,
        " " if press.shift => Some(KeyAction::Prev),
        " " => Some(KeyAction::Next),
        "Escape" => Some(KeyAction::Escape),
        _ => None,
    }
}

/// Up and Down walk the book's links on the page shown, `Some(true)` for
/// the next (V1287). Down from a control in the bar enters the page's links;
/// Up there is left alone.
pub fn link_key(press: KeyPress<'_>) -> Option<bool> {
    if press.ctrl || press.meta || press.alt || press.shift || press.target == KeyTarget::Field {
        return None;
    }
    match (press.key, press.target) {
        ("ArrowDown", _) => Some(true),
        ("ArrowUp", KeyTarget::Page) => Some(false),
        _ => None,
    }
}

/// How the reader reached a place in the book other than by turning pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JumpVia {
    /// A link inside the book.
    Link,
    /// A row of the contents panel.
    Contents,
}

impl JumpVia {
    /// A stable name for logs.
    pub fn label(self) -> &'static str {
        match self {
            JumpVia::Link => "link",
            JumpVia::Contents => "contents",
        }
    }

    /// A link offers the way back to where it was followed; a contents row
    /// starts afresh (V1288).
    pub fn offers_return(self) -> bool {
        self == JumpVia::Link
    }
}

/// How far Space, Page Up and Down and the vertical arrows scroll a fit-width
/// page, as a share of the host's height (a little under a screenful, so a
/// line stays in view across the jump).
pub const PDF_SCROLL_STEP: f64 = 0.9;

/// A scroll position within a tolerance of this many px counts as the edge.
const SCROLL_EDGE_PX: f64 = 1.0;

/// Where the PDF host is scrolled, in CSS px.
#[derive(Debug, Clone, Copy)]
pub struct HostScroll {
    pub top: f64,
    pub client_height: f64,
    pub scroll_height: f64,
}

/// What a key does to a PDF page.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PdfKey {
    /// Turn to the next (`true`) or previous page.
    Turn(bool),
    /// Scroll the page by this many px (negative is up).
    Scroll(f64),
}

/// The meaning of a press on a PDF page. A fit-page page only turns. A
/// fit-width page is taller than the window, so Space, Page Up and Down and
/// the vertical arrows scroll it and turn only once it is already at the
/// end (or the start, going back); otherwise the lower part of a tall page
/// could not be reached from a keyboard or a TV remote. Left and Right still
/// turn. Escape is the caller's.
pub fn pdf_key(press: KeyPress<'_>, fit: PdfFit, scroll: HostScroll) -> Option<PdfKey> {
    let action = match (press.key, fit) {
        // The vertical arrows mean the page keys, with the same modifier and
        // focus rules, only where the page scrolls.
        ("ArrowDown", PdfFit::Width) => key_action(KeyPress {
            key: "PageDown",
            ..press
        }),
        ("ArrowUp", PdfFit::Width) => key_action(KeyPress {
            key: "PageUp",
            ..press
        }),
        _ => key_action(press),
    }?;
    let forward = match action {
        KeyAction::Next => true,
        KeyAction::Prev => false,
        KeyAction::Escape => return None,
    };
    let scrolls = fit == PdfFit::Width
        && matches!(
            press.key,
            " " | "PageDown" | "PageUp" | "ArrowDown" | "ArrowUp"
        );
    let known = [scroll.top, scroll.client_height, scroll.scroll_height]
        .iter()
        .all(|v| v.is_finite());
    if !scrolls || !known {
        return Some(PdfKey::Turn(forward));
    }
    let at_end = scroll.top + scroll.client_height >= scroll.scroll_height - SCROLL_EDGE_PX;
    let at_start = scroll.top <= SCROLL_EDGE_PX;
    let step = scroll.client_height * PDF_SCROLL_STEP;
    Some(match (forward, at_end, at_start) {
        (true, true, _) | (false, _, true) => PdfKey::Turn(forward),
        (true, false, _) => PdfKey::Scroll(step),
        (false, _, false) => PdfKey::Scroll(-step),
    })
}

/// `fraction` of the book read as a whole percent, 0 to 100.
pub fn percent(fraction: f64) -> u32 {
    if !fraction.is_finite() {
        return 0;
    }
    // The nudge keeps 0.42 stored as an f32 (0.41999998) from reading 41.
    (fraction.clamp(0.0, 1.0) * 100.0 + 1e-4).floor() as u32
}

/// The progress line's text, such as `42%`.
pub fn percent_label(fraction: f64) -> String {
    format!("{}%", percent(fraction))
}

/// The progress line's text: for a PDF the page too, such as `Page 3 of 12 ·
/// 25%`. `page` is the page index (from 0) and the page count.
pub fn progress_label(fraction: f64, page: Option<(usize, usize)>) -> String {
    match page {
        Some((index, count)) => format!(
            "Page {} of {count} · {}",
            index.saturating_add(1),
            percent_label(fraction)
        ),
        None => percent_label(fraction),
    }
}

/// The title page's button for a book with a saved place: part read shows
/// how far, never 0% or 100%.
pub fn continue_label(fraction: f32) -> Option<String> {
    let f = f64::from(fraction);
    (f.is_finite() && f > 0.0).then(|| format!("Continue reading · {}%", percent(f).clamp(1, 99),))
}

/// The fraction to store: the end of the book reads as 1.
pub fn saved_fraction(progress: f64, at_end: bool) -> f32 {
    if at_end {
        return 1.0;
    }
    let p = if progress.is_finite() { progress } else { 0.0 };
    p.clamp(0.0, FINISHED_BELOW) as f32
}

/// Progress short of the last page stays under the finished mark, so only
/// reaching the end marks a book read.
const FINISHED_BELOW: f64 = FINISHED - 0.001;

/// Where a book's bytes are, for the reader and for the Download link.
pub fn download_href(id: ItemRef) -> String {
    format!("/Items/{id}/Download")
}

/// Where version `version` of a book has its bytes (V1391); `""` is the
/// book's own file.
pub fn version_href(id: ItemRef, version: &str) -> String {
    if version.is_empty() {
        return download_href(id);
    }
    let version: String = url_safe(version);
    format!("/Items/{id}/Download?mediaSourceId={id}-{version}")
}

/// The box a comic's pages are fitted to by the server. Fixed, so the server
/// caches one copy per comic whatever the window.
pub const COMIC_BOX: (u32, u32) = (2400, 3000);

/// Where version `version` of a comic has its pages: the server answers a CBZ
/// of PNG/JPEG pictures fitted to [`COMIC_BOX`], named `page-0001.png`…, so
/// every comic container (CBZ, CBT, CB7) reads the same here. A CBR it cannot
/// read answers 422 with the reason.
pub fn comic_href(id: ItemRef, version: &str) -> String {
    let base = version_href(id, version);
    let joiner = if base.contains('?') { '&' } else { '?' };
    format!(
        "{base}{joiner}pages=pictures&maxWidth={}&maxHeight={}",
        COMIC_BOX.0, COMIC_BOX.1
    )
}

/// The page pictures of a comic, in reading order. The server names them
/// `page-0001.png`… so name order is reading order; the archive's own
/// directory order may not be. Entries that are not pictures (directories,
/// stray files) are left out.
pub fn comic_page_order<S: AsRef<str>>(names: &[S]) -> Vec<usize> {
    let mut pages: Vec<usize> = (0..names.len())
        .filter(|&i| comic_page_mime(names[i].as_ref()).is_some())
        .collect();
    pages.sort_by(|&a, &b| names[a].as_ref().cmp(names[b].as_ref()));
    pages
}

/// The image type of a comic page by its file name; `None` for a file that
/// is not a page the browser can show.
pub fn comic_page_mime(name: &str) -> Option<&'static str> {
    let leaf = name.rsplit('/').next().unwrap_or(name);
    let ext = leaf.rsplit_once('.')?.1.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        _ => None,
    }
}

/// A comic page's picture once it has loaded (`decoded`) or failed to, or
/// `None` when the event is stale: the element is still busy with a newer
/// picture (`complete` is false), so the event was the earlier one's. Else:
/// whether to scroll to its foot, and the text shown in its place. Going back
/// asks for the foot in the turn it was made (`asked_in`); the foot is landed
/// at only while that turn is still `turn`, so a picture of an older turn
/// never scrolls the page. A picture that cannot be decoded has no height,
/// so it is never landed at, and it says which page failed.
pub fn comic_page_settled(
    page: usize,
    asked_in: Option<u64>,
    turn: u64,
    complete: bool,
    decoded: bool,
) -> Option<(bool, String)> {
    if !complete {
        return None;
    }
    let to_foot = decoded && asked_in == Some(turn);
    let alt = if decoded {
        String::new()
    } else {
        format!("Page {} cannot be shown.", page.saturating_add(1))
    };
    Some((to_foot, alt))
}

/// A version id as it goes in a URL: the server issues ASCII letters, digits
/// and `-`, and nothing else is let through.
fn url_safe(version: &str) -> String {
    version
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect()
}

/// The book as version `version` reads (V1391): another format of it may be
/// one the reader opens, or one it cannot. The primary (`""`), or a version
/// the detail does not list, is `book` as the server sent it.
pub fn version_book(book: &Book, versions: &[pharos_client::api::Version], version: &str) -> Book {
    let chosen = versions
        .iter()
        .find(|v| !version.is_empty() && v.id == version);
    match chosen {
        Some(v) => Book {
            format: format_of_container(&v.container),
            ..book.clone()
        },
        None => book.clone(),
    }
}

/// Whether a copy kept offline as `kept` serves an open of `book` with
/// `picked` chosen on the title page (V1391): yes when nothing is picked, or
/// the pick is gone, or it reads as the kept format; a pick of another format
/// is fetched instead.
pub fn kept_copy_serves(
    kept: BookFormat,
    book: &Book,
    versions: &[pharos_client::api::Version],
    picked: &str,
) -> bool {
    version_book(book, versions, picked).format == kept
        || !versions
            .iter()
            .any(|v| !picked.is_empty() && v.id == picked)
}

/// The version to fetch in place of a copy kept as `kept` that this device
/// lost: the book's own file (`""`) when it reads as `kept`, else the first
/// version that does; `None` when the server offers the format no longer.
pub fn version_for_format(
    book: &Book,
    versions: &[pharos_client::api::Version],
    kept: BookFormat,
) -> Option<String> {
    if book.format == kept {
        return Some(String::new());
    }
    versions
        .iter()
        .find(|v| !v.id.is_empty() && format_of_container(&v.container) == kept)
        .map(|v| v.id.clone())
}

/// The format a version's container reads as; a container the reader does
/// not know is unreadable.
fn format_of_container(container: &str) -> BookFormat {
    match container.to_ascii_lowercase().as_str() {
        "epub" => BookFormat::Epub,
        "pdf" => BookFormat::Pdf,
        "cbz" | "cbr" | "cbt" | "cb7" => BookFormat::Comic,
        _ => BookFormat::Unreadable,
    }
}

/// What a book's title page offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BookAction {
    /// A Read button with this label.
    Read(String),
    /// No Read button, and this line says why (V353).
    Closed(&'static str),
}

pub fn book_action(book: &Book, position: Option<&ReadPosition>) -> BookAction {
    match book.format {
        // A comic opens like a PDF. The title page cannot tell a CBR (which
        // the server refuses) from a CBZ, so the refusal's reason shows on
        // the failure screen instead.
        BookFormat::Epub | BookFormat::Pdf | BookFormat::Comic => BookAction::Read(
            position
                .and_then(|p| continue_label(p.fraction))
                .unwrap_or_else(|| "Read".to_owned()),
        ),
        BookFormat::Unreadable => {
            BookAction::Closed("Locked to a Kindle (DRM). Pharos can't open it.")
        }
    }
}

/// The saved locator, if it is one this reader wrote.
/// Where to open an EPUB from a saved place: its locator when this reader
/// wrote it, else the share of the book another reader saved with it (a
/// Kobo's `kobo1:` place, spec 051 FR-105/FR-106). Nothing for the start.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Place {
    /// This reader's locator, with the share saved beside it: a section
    /// with no text (pictures) has no offset to name a page by, so it opens
    /// at the share instead (CR #1626).
    At(Locator, f64),
    Fraction(f64),
}

pub fn resume_target(locator: &str, fraction: f32) -> Option<Place> {
    let f = f64::from(fraction);
    if let Some(at) = saved_locator(locator) {
        let share = if f.is_finite() {
            f.clamp(0.0, 1.0)
        } else {
            0.0
        };
        return Some(Place::At(at, share));
    }
    (f.is_finite() && f > 0.0).then_some(Place::Fraction(f.min(1.0)))
}

/// When a Go there is kept as read: at the offered reading's own time,
/// unless the reader turned a page since opening, whose save is newer;
/// then now, so the chosen place is the newest choice and the kept store
/// takes it over that turn (CR #1626).
pub fn go_read_at(offered_at_ms: i64, turned: bool, now_ms: i64) -> i64 {
    if turned {
        offered_at_ms.max(now_ms)
    } else {
        offered_at_ms
    }
}

/// The offers answered, as kept: one `user/id=read_at_ms` line per
/// account and book. The reading `user` last answered in book `id`, so
/// each is offered once to that account, never kept from another
/// (CR #1626).
pub fn answered_in(text: &str, user: &str, id: &str) -> Option<i64> {
    let key = format!("{user}/{id}");
    text.lines()
        .filter_map(|l| l.split_once('='))
        .find(|(k, _)| *k == key)
        .and_then(|(_, at)| at.parse().ok())
}

/// `text` with `user`'s answer to the reading at `read_at_ms` in book `id`,
/// replacing their earlier one there; the latest `keep` lines stay. A line
/// of no account (kept before answers had one) goes.
pub fn with_answer(text: &str, user: &str, id: &str, read_at_ms: i64, keep: usize) -> String {
    let key = format!("{user}/{id}");
    let mut lines: Vec<&str> = text
        .lines()
        .filter(|l| {
            l.split_once('=')
                .is_some_and(|(k, _)| k != key && k.contains('/'))
        })
        .collect();
    let line = format!("{key}={read_at_ms}");
    lines.push(&line);
    let skip = lines.len().saturating_sub(keep);
    lines[skip..].join("\n")
}

/// The offer of another device's further place (spec 051 FR-106).
pub fn offer_label(fraction: f32) -> String {
    format!(
        "Another device reached {}. Go there?",
        percent_label(f64::from(fraction))
    )
}

pub fn saved_locator(text: &str) -> Option<Locator> {
    text.parse().ok()
}

/// Where a PDF page is drawn and how many pixels it takes (spec 023 US5).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PdfLayout {
    pub css_width: f64,
    pub css_height: f64,
    /// The height to ask the engine for; the width follows the page.
    pub render_height: u32,
}

/// The size of a page whose width over height is `aspect`, in a window
/// `viewport_w` by `viewport_h` CSS px, on a screen of `pixel_ratio`. A
/// window or page with no size is treated as 1 px, never zero.
pub fn pdf_layout(
    viewport_w: f64,
    viewport_h: f64,
    aspect: f64,
    fit: PdfFit,
    pixel_ratio: f64,
) -> PdfLayout {
    let positive = |v: f64, or: f64| if v.is_finite() && v > 0.0 { v } else { or };
    let (vw, vh) = (positive(viewport_w, 1.0), positive(viewport_h, 1.0));
    let aspect = positive(aspect, 1.0);
    let css_height = match fit {
        PdfFit::Page => vh.min(vw / aspect),
        PdfFit::Width => vw / aspect,
    };
    let css_width = css_height * aspect;
    let ratio = positive(pixel_ratio, 1.0).min(PDF_MAX_PIXEL_RATIO);
    // Neither side of the backing store passes the cap, so a very wide page
    // is drawn shorter, not wider.
    let cap = f64::from(PDF_MAX_SIDE_PX).min(f64::from(PDF_MAX_SIDE_PX) / aspect);
    let render_height = (css_height * ratio).min(cap).round().max(1.0) as u32;
    PdfLayout {
        css_width,
        css_height,
        render_height,
    }
}

/// The page index a turn reaches from `index` in a book of `count` pages,
/// or `None` at either end.
pub fn turn_to(index: usize, count: usize, forward: bool) -> Option<usize> {
    if forward {
        let next = index.checked_add(1)?;
        (next < count).then_some(next)
    } else {
        index.checked_sub(1)
    }
}

/// The one page worth drawing ahead of time: the next. A page turned back to
/// is drawn when asked for, so one spare canvas is all the reader holds.
pub fn prerender_index(index: usize, count: usize) -> Option<usize> {
    turn_to(index, count, true)
}

/// What a click `x` (0 at the page's left edge, 1 at its right) asks for: the
/// outer thirds turn the page, the middle does nothing.
pub fn tap_action(x: f64) -> Option<KeyAction> {
    if x < 1.0 / 3.0 {
        Some(KeyAction::Prev)
    } else if x > 2.0 / 3.0 {
        Some(KeyAction::Next)
    } else {
        None
    }
}

/// What a touch or pen drag of `dx` px (negative is leftwards) asks for.
pub fn swipe_action(dx: f64) -> Option<KeyAction> {
    if !dx.is_finite() || dx.abs() < SWIPE_PX {
        None
    } else if dx < 0.0 {
        Some(KeyAction::Next)
    } else {
        Some(KeyAction::Prev)
    }
}

/// The locator to save for the page at `index` (from 0).
pub fn pdf_locator(index: usize) -> String {
    PageLocator::from_index(index).to_string()
}

/// The page index a saved locator names, held inside a book of `count`
/// pages; anything that is not a `pdf1` locator opens the first page.
pub fn pdf_saved_index(text: &str, count: usize) -> usize {
    text.parse::<PageLocator>()
        .map_or(0, PageLocator::index)
        .min(count.saturating_sub(1))
}

/// Progress through a PDF at the page `index`: the page over the count.
pub fn pdf_progress(index: usize, count: usize) -> f64 {
    page_progress(index, count)
}

/// One line of the table of contents panel.
#[derive(Debug, Clone, PartialEq)]
pub struct TocRow {
    pub depth: usize,
    pub title: String,
    /// `None` for a heading with no link of its own.
    pub target: Option<quire::Target>,
}

/// The table of contents as one list, children after their parent.
pub fn flatten_toc(entries: &[TocEntry]) -> Vec<TocRow> {
    fn walk(entries: &[TocEntry], depth: usize, out: &mut Vec<TocRow>) {
        for e in entries {
            out.push(TocRow {
                depth,
                title: e.title.trim().to_owned(),
                target: e.target.clone(),
            });
            walk(&e.children, depth.saturating_add(1), out);
        }
    }
    let mut out = Vec::new();
    walk(entries, 0, &mut out);
    out
}

/// The chapter a place in reading-order item `spine` falls in: the last
/// contents row that starts in that item or before it (the first of several
/// starting in the same item).
pub fn chapter_of(toc: &[TocRow], spine: u32) -> Option<&str> {
    let mut best: Option<(usize, &str)> = None;
    for row in toc {
        let Some(target) = &row.target else {
            continue;
        };
        let fits = u32::try_from(target.spine).is_ok_and(|s| s <= spine);
        if fits && best.is_none_or(|(at, _)| target.spine > at) {
            best = Some((target.spine, row.title.as_str()));
        }
    }
    best.map(|(_, title)| title).filter(|t| !t.is_empty())
}

/// Where an annotation sits, as the reader reads it: the chapter of an EPUB
/// place, a PDF's page, an audiobook's time.
pub fn place_label(spot: super::annotate::Spot, toc: &[TocRow]) -> String {
    use super::annotate::Spot;
    match spot {
        Spot::Text(l) => chapter_of(toc, l.spine).map_or_else(
            || format!("Section {}", u64::from(l.spine) + 1),
            str::to_owned,
        ),
        Spot::Page(p) => format!("Page {}", p.page()),
        Spot::Time(ms) => super::playback::clock(ms),
        Spot::Kobo => "From the Kobo".to_owned(),
        Spot::Other => "Another reader's place".to_owned(),
    }
}

/// One match of a search inside a section's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextHit {
    /// Where the match starts, in UTF-16 units into the section's text, as
    /// [`Locator::offset`] counts.
    pub offset: u32,
    /// The match with some words either side, on one line.
    pub snippet: String,
}

/// Characters of context kept either side of a match.
const SNIPPET_BEFORE: usize = 40;
const SNIPPET_AFTER: usize = 60;

/// `c` as it is matched, case folded: down, up, down. One character may fold
/// to several ('ß' to "ss"); a final sigma folds as any sigma.
///
/// This is not Unicode's case folding (CaseFolding.txt) character for
/// character: the table folds Cherokee to its capitals ('ꭰ' to 'Ꭰ') where
/// this gives the small letter ('Ꭰ' to 'ꭰ'). What a search needs is that two
/// spellings that differ only in case fold alike, and this does that for the
/// same pairs as the C+F fold, Cherokee included, since text and query fold
/// the same way. Two characters are kept apart by hand: 'İ' is matched as a
/// plain 'i', as it is typed (the table's T fold, not its F fold "i̇"), and
/// dotless 'ı' folds to itself, as in the table (up and down again would
/// make it 'i').
fn fold(c: char) -> impl Iterator<Item = char> {
    let c = if c == 'İ' { 'i' } else { c };
    let kept = (c == 'ı').then_some(c);
    let rest = kept.is_none().then(|| {
        c.to_lowercase()
            .flat_map(char::to_uppercase)
            .flat_map(char::to_lowercase)
    });
    kept.into_iter().chain(rest.into_iter().flatten())
}

/// The query as it is matched: trimmed and case folded. Empty when there is
/// nothing to look for.
pub fn search_query(query: &str) -> Vec<char> {
    query.trim().chars().flat_map(fold).collect()
}

/// Which search is running: a later one makes an earlier one stale.
#[derive(Debug, Default)]
pub struct SearchRun(std::cell::Cell<u32>);

impl SearchRun {
    /// Starts a search for `query`: its number and the folded query. The
    /// number moves on even for an empty query, so a search still running
    /// cannot put its results over the cleared list.
    pub fn start(&self, query: &str) -> (u32, Vec<char>) {
        let run = self.0.get().wrapping_add(1);
        self.0.set(run);
        (run, search_query(query))
    }

    pub fn is_current(&self, run: u32) -> bool {
        self.0.get() == run
    }
}

/// Up to `cap` matches of `query` (from [`search_query`]) in `text`, case
/// ignored, in order, none overlapping.
pub fn find_in_text(text: &str, query: &[char], cap: usize) -> Vec<TextHit> {
    let mut hits = Vec::new();
    if query.is_empty() || cap == 0 {
        return hits;
    }
    let chars: Vec<char> = text.chars().collect();
    // The folded text, and for each of its characters the one of `chars` it
    // came from: folding can change the length.
    let (folded, from_char): (Vec<char>, Vec<usize>) = chars
        .iter()
        .enumerate()
        .flat_map(|(at, c)| fold(*c).map(move |f| (f, at)))
        .unzip();
    let mut units = 0usize;
    let mut unit_at = Vec::with_capacity(chars.len());
    for c in &chars {
        unit_at.push(units);
        units = units.saturating_add(c.len_utf16());
    }
    let mut i = 0usize;
    while i + query.len() <= folded.len() {
        if folded.get(i..i + query.len()) == Some(query) {
            let start = from_char.get(i).copied().unwrap_or(0);
            let last = from_char.get(i + query.len() - 1).copied().unwrap_or(start);
            let from = start.saturating_sub(SNIPPET_BEFORE);
            let to = (last + 1 + SNIPPET_AFTER).min(chars.len());
            let piece: String = chars.get(from..to).unwrap_or_default().iter().collect();
            let mut snippet = piece.split_whitespace().collect::<Vec<_>>().join(" ");
            if from > 0 {
                snippet.insert(0, '…');
            }
            if to < chars.len() {
                snippet.push('…');
            }
            hits.push(TextHit {
                offset: u32::try_from(unit_at.get(start).copied().unwrap_or(0)).unwrap_or(u32::MAX),
                snippet,
            });
            if hits.len() >= cap {
                break;
            }
            // Past the whole of the last character matched.
            i += query.len();
            while from_char.get(i) == Some(&last) {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    hits
}

/// The line over a search's results.
pub fn search_summary(hits: usize, capped: bool) -> String {
    match (hits, capped) {
        (0, _) => "No matches in this book.".to_owned(),
        (1, _) => "1 match.".to_owned(),
        (n, false) => format!("{n} matches."),
        (n, true) => format!("The first {n} matches. Search for more words to narrow it."),
    }
}

/// Search reads the book's text, which a PDF here does not expose.
pub const PDF_SEARCH_NOTE: &str =
    "Search works in EPUB books. This PDF is drawn as pictures of its pages, with no text to search.";

/// Highlights need the book's text, which a PDF here does not expose.
pub const PDF_HIGHLIGHT_NOTE: &str =
    "Highlights and notes work in EPUB books. Bookmarks work here.";

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use quire::Target;

    #[test]
    fn a_go_after_a_turn_is_newer_than_the_turn() {
        assert_eq!(go_read_at(9_000, false, 50_000), 9_000);
        assert_eq!(go_read_at(9_000, true, 50_000), 50_000);
        assert_eq!(go_read_at(9_000, true, 0), 9_000, "no clock: never older");
    }

    #[test]
    fn an_offer_answered_by_one_account_is_not_another_s() {
        let text = with_answer("", "u1", "7", 9_000, 50);
        assert_eq!(answered_in(&text, "u1", "7"), Some(9_000));
        assert_eq!(answered_in(&text, "u2", "7"), None);
        let text = with_answer(&text, "u2", "7", 5_000, 50);
        let text = with_answer(&text, "u1", "7", 12_000, 50);
        assert_eq!(answered_in(&text, "u1", "7"), Some(12_000));
        assert_eq!(answered_in(&text, "u2", "7"), Some(5_000));
        // A line of no account is nobody's, and goes at the next answer.
        assert_eq!(answered_in("7=9000", "u1", "7"), None);
        assert_eq!(with_answer("7=9000", "u1", "8", 1, 50), "u1/8=1");
        // The latest stay.
        let mut text = String::new();
        for n in 0..60 {
            text = with_answer(&text, "u1", &n.to_string(), n, 50);
        }
        assert_eq!(text.lines().count(), 50);
        assert_eq!(answered_in(&text, "u1", "9"), None);
        assert_eq!(answered_in(&text, "u1", "59"), Some(59));
    }

    fn pending(locator: &str, read_at_ms: i64) -> PendingSave {
        PendingSave {
            locator: locator.into(),
            fraction: 0.5,
            read_at_ms,
        }
    }

    #[test]
    fn only_a_reader_who_turned_a_page_has_a_place_to_save() {
        assert!(!save_is_news(false));
        assert!(save_is_news(true));
    }

    #[test]
    fn a_queued_save_replaces_an_older_one_but_not_a_newer() {
        let book = ItemRef::Real(7);
        let mut q = PendingSaves::default();
        q.queue(book, pending("a", 100));
        q.queue(book, pending("b", 200));
        q.queue(book, pending("stale", 150));
        assert_eq!(q.entries(), vec![(book, pending("b", 200))]);
        q.queue(ItemRef::Synth(2), pending("other", 50));
        assert_eq!(q.len(), 2);
    }

    #[test]
    fn a_queue_forgets_only_the_save_the_server_answered() {
        let book = ItemRef::Real(7);
        let mut q = PendingSaves::default();
        q.queue(book, pending("a", 100));
        q.queue(book, pending("b", 200));
        assert!(
            !q.answered(book, &pending("a", 100)),
            "a newer one is queued"
        );
        assert!(q.contains(book));
        assert!(q.answered(book, &pending("b", 200)));
        assert!(q.is_empty());
    }

    #[test]
    fn the_queue_round_trips_and_survives_garbage() {
        let mut q = PendingSaves::default();
        q.queue(ItemRef::Real(1), pending("epub:3:10", 1_700_000_000_123));
        q.queue(ItemRef::Real(2), pending("pdf:4", 1_700_000_000_456));
        assert_eq!(PendingSaves::parse(&q.to_text()), q);
        for text in ["", "nope", "[]", "{\"1\":"] {
            assert!(PendingSaves::parse(text).is_empty(), "{text}");
        }
        let (odd, dropped) = PendingSaves::parse_counting(
            r#"{"not an id":{"locator":"x","fraction":0.1,"read_at_ms":1},"7":{"locator":"y","fraction":0.2,"read_at_ms":2}}"#,
        );
        assert_eq!(
            (odd.len(), dropped),
            (1, 1),
            "a key that is no item id is dropped"
        );
        assert!(odd.contains(ItemRef::Real(7)));
    }

    #[test]
    fn entries_go_oldest_reading_first_and_the_queue_is_bounded() {
        let mut q = PendingSaves::default();
        for n in 0..=PENDING_MAX_ENTRIES as u64 {
            q.queue(ItemRef::Real(n), pending("x", 1_000 + n as i64));
        }
        assert_eq!(q.len(), PENDING_MAX_ENTRIES);
        assert!(!q.contains(ItemRef::Real(0)), "the oldest reading goes");
        let times: Vec<i64> = q.entries().iter().map(|(_, s)| s.read_at_ms).collect();
        assert!(times.windows(2).all(|w| w[0] <= w[1]));
    }

    #[test]
    fn retries_back_off_to_a_ceiling() {
        let delays: Vec<u32> = (0..8).map(retry_delay_ms).collect();
        assert_eq!(
            delays,
            vec![2_000, 4_000, 8_000, 16_000, 32_000, 60_000, 60_000, 60_000]
        );
        assert_eq!(retry_delay_ms(500), RETRY_MAX_MS);
    }

    #[test]
    fn only_a_refusal_is_not_retried() {
        let api = |kind| ClientError::Api {
            kind,
            reason: String::new(),
            trace_id: String::new(),
        };
        // `ClientError::Rpc` (a dropped socket) is retried; capnp is not a
        // host dependency, so the Playwright offline test covers it.
        for kind in ["unavailable", "limit", "revoked"] {
            assert!(retryable(&api(kind)), "{kind} is held and retried");
            assert!(retryable_kind(kind), "{kind}");
        }
        for kind in ["invalid", "notFound", "notPermitted"] {
            assert!(!retryable(&api(kind)), "{kind}");
        }
    }

    #[test]
    fn settings_round_trip_through_their_text() {
        let s = ReaderSettings {
            font_px: 26,
            line_height_x10: 20,
            margin_px: 72,
            typeface: Typeface::Serif,
            theme: PageTheme::Night,
            pdf_fit: PdfFit::Width,
        };
        assert_eq!(ReaderSettings::parse(&s.to_text()), s);
    }

    #[test]
    fn unreadable_settings_are_the_defaults() {
        for text in ["", "nope", "[]", "{\"font_px\":"] {
            assert_eq!(ReaderSettings::parse(text), ReaderSettings::default());
        }
    }

    #[test]
    fn stored_numbers_snap_to_a_step_and_missing_ones_default() {
        let s = ReaderSettings::parse(r#"{"font_px":9000,"margin_px":0,"theme":"sepia"}"#);
        assert_eq!(s.font_px, 44);
        assert_eq!(s.margin_px, 12);
        assert_eq!(s.theme, PageTheme::Sepia);
        assert_eq!(s.line_height_x10, 15);
        // A theme this build lacks makes the whole value unreadable: defaults.
        let t = ReaderSettings::parse(r#"{"theme":"neon","font_px":22}"#);
        assert_eq!(t, ReaderSettings::default());
    }

    #[test]
    fn font_steps_stop_at_either_end() {
        let mut s = ReaderSettings::default();
        for _ in 0..20 {
            s = s.font_step(1);
        }
        assert_eq!(s.font_px, 44);
        assert!(!s.can_step_font(1));
        assert!(s.can_step_font(-1));
        for _ in 0..20 {
            s = s.font_step(-1);
        }
        assert_eq!(s.font_px, 14);
        assert!(!s.can_step_font(-1));
        assert_eq!(ReaderSettings::default().font_step(1).font_px, 20);
    }

    #[test]
    fn line_height_reads_as_a_ratio_and_margins_have_names() {
        assert!((ReaderSettings::default().line_height() - 1.5).abs() < f64::EPSILON);
        let names: Vec<&str> = MARGINS.iter().map(|m| margin_label(*m)).collect();
        assert_eq!(names, ["None", "Narrow", "Medium", "Wide"]);
    }

    #[test]
    fn a_place_this_reader_cannot_read_opens_at_its_fraction() {
        assert_eq!(
            resume_target("epub1:3:40", 0.5),
            Some(Place::At(
                Locator {
                    spine: 3,
                    offset: 40
                },
                0.5
            ))
        );
        assert_eq!(
            resume_target("kobo1:40:300", 0.63),
            Some(Place::Fraction(f64::from(0.63f32)))
        );
        assert_eq!(resume_target("kobo1:0:0", 0.0), None);
        assert_eq!(resume_target("", f32::NAN), None);
        // The share rides with this reader's own place, for a section with
        // no text to place an offset in.
        assert!(matches!(
            resume_target("epub1:0:0", f32::NAN),
            Some(Place::At(_, share)) if share == 0.0
        ));
        assert_eq!(offer_label(0.63), "Another device reached 63%. Go there?");
    }

    #[test]
    fn the_same_place_at_a_new_fraction_is_a_new_save() {
        assert_ne!(save_key("epub1:2:0", 0.5), save_key("epub1:2:0", 1.0));
        assert_eq!(save_key("epub1:2:0", 0.5), save_key("epub1:2:0", 0.5));
    }

    #[test]
    fn only_weak_devices_are_capped() {
        let desktop = "Mozilla/5.0 (X11; Linux x86_64) Chrome/130";
        assert_eq!(size_cap(DeviceClass::Desktop, desktop), None);
        assert_eq!(
            size_cap(DeviceClass::Tv, desktop),
            Some(WEAK_DEVICE_MAX_BYTES)
        );
        assert_eq!(
            size_cap(DeviceClass::Phone, desktop),
            Some(WEAK_DEVICE_MAX_BYTES)
        );
        // A headset reports as a desktop; its agent says otherwise.
        for ua in [
            "Mozilla/5.0 OculusBrowser/38.0 Chrome/130",
            "Mozilla/5.0 (Quest 3)",
        ] {
            assert_eq!(
                size_cap(DeviceClass::Desktop, ua),
                Some(WEAK_DEVICE_MAX_BYTES)
            );
        }
    }

    #[test]
    fn a_book_over_the_cap_is_refused_and_an_unknown_size_is_not() {
        let cap = Some(WEAK_DEVICE_MAX_BYTES);
        assert_eq!(
            check_size(Some(WEAK_DEVICE_MAX_BYTES), cap),
            SizeVerdict::Open
        );
        assert_eq!(
            check_size(Some(WEAK_DEVICE_MAX_BYTES + 1), cap),
            SizeVerdict::TooBig {
                bytes: WEAK_DEVICE_MAX_BYTES + 1,
                cap: WEAK_DEVICE_MAX_BYTES
            }
        );
        assert_eq!(check_size(None, cap), SizeVerdict::OpenUnknown);
        assert_eq!(check_size(Some(u64::MAX), None), SizeVerdict::Open);
        assert_eq!(check_size(None, None), SizeVerdict::Open);
        assert!(too_big_message(214 * 1024 * 1024, WEAK_DEVICE_MAX_BYTES).contains("214 MB"));
    }

    #[test]
    fn saves_wait_five_seconds_but_leaving_does_not() {
        let mut gate = SaveGate::default();
        assert!(gate.due("epub1:0:0", 1_000.0, false), "the first goes");
        gate.sent("epub1:0:0", 1_000.0);
        assert!(!gate.due("epub1:0:10", 3_000.0, false), "too soon");
        assert!(gate.due("epub1:0:10", 6_000.0, false), "5 s on");
        assert!(gate.due("epub1:0:10", 3_000.0, true), "leaving is forced");
        assert!(
            !gate.due("epub1:0:0", 60_000.0, true),
            "the server has this place already"
        );
    }

    fn press(key: &str) -> KeyPress<'_> {
        KeyPress {
            key,
            ctrl: false,
            meta: false,
            alt: false,
            shift: false,
            target: KeyTarget::Page,
        }
    }

    /// V1287: Up and Down walk the page's links, from the page and (Down
    /// only) from the bar; a field, a modifier or another key is not theirs.
    #[test]
    fn up_and_down_walk_the_links() {
        assert_eq!(link_key(press("ArrowDown")), Some(true));
        assert_eq!(link_key(press("ArrowUp")), Some(false));
        let on = |key, target| {
            link_key(KeyPress {
                target,
                ..press(key)
            })
        };
        assert_eq!(on("ArrowDown", KeyTarget::Control), Some(true));
        assert_eq!(on("ArrowUp", KeyTarget::Control), None);
        assert_eq!(on("ArrowDown", KeyTarget::Field), None);
        assert_eq!(
            link_key(KeyPress {
                shift: true,
                ..press("ArrowDown")
            }),
            None
        );
        assert_eq!(
            link_key(KeyPress {
                alt: true,
                ..press("ArrowUp")
            }),
            None
        );
        for k in ["ArrowLeft", "ArrowRight", "Enter", " ", "PageDown"] {
            assert_eq!(link_key(press(k)), None, "{k}");
        }
    }

    /// V1288: only a link followed offers the way back.
    #[test]
    fn a_link_offers_return_and_contents_does_not() {
        assert!(JumpVia::Link.offers_return());
        assert!(!JumpVia::Contents.offers_return());
        assert_ne!(JumpVia::Link.label(), JumpVia::Contents.label());
    }

    #[test]
    fn keys_turn_pages() {
        for k in ["ArrowRight", "PageDown", " "] {
            assert_eq!(key_action(press(k)), Some(KeyAction::Next), "{k}");
        }
        for k in ["ArrowLeft", "PageUp"] {
            assert_eq!(key_action(press(k)), Some(KeyAction::Prev), "{k}");
        }
        assert_eq!(key_action(press("Escape")), Some(KeyAction::Escape));
        assert_eq!(key_action(press("a")), None);
        assert_eq!(key_action(press("Enter")), None);
    }

    #[test]
    fn shift_space_turns_back() {
        let back = KeyPress {
            shift: true,
            ..press(" ")
        };
        assert_eq!(key_action(back), Some(KeyAction::Prev));
    }

    const TALL: HostScroll = HostScroll {
        top: 0.0,
        client_height: 700.0,
        scroll_height: 2000.0,
    };

    #[test]
    fn a_fit_page_pdf_only_turns() {
        let page = |k| pdf_key(press(k), PdfFit::Page, TALL);
        assert_eq!(page(" "), Some(PdfKey::Turn(true)));
        assert_eq!(page("PageUp"), Some(PdfKey::Turn(false)));
        assert_eq!(page("ArrowRight"), Some(PdfKey::Turn(true)));
        assert_eq!(page("ArrowDown"), None, "nothing to scroll");
        assert_eq!(page("Escape"), None);
        assert_eq!(page("a"), None);
    }

    #[test]
    fn a_fit_width_pdf_scrolls_to_its_end_before_it_turns() {
        let width = |k, scroll| pdf_key(press(k), PdfFit::Width, scroll);
        let at = |top| HostScroll { top, ..TALL };
        for k in [" ", "PageDown", "ArrowDown"] {
            assert_eq!(width(k, at(0.0)), Some(PdfKey::Scroll(630.0)), "{k}");
            assert_eq!(width(k, at(600.0)), Some(PdfKey::Scroll(630.0)), "{k}");
            assert_eq!(
                width(k, at(1300.0)),
                Some(PdfKey::Turn(true)),
                "{k} at the end"
            );
        }
        for k in ["PageUp", "ArrowUp"] {
            assert_eq!(width(k, at(1300.0)), Some(PdfKey::Scroll(-630.0)), "{k}");
            assert_eq!(
                width(k, at(0.0)),
                Some(PdfKey::Turn(false)),
                "{k} at the start"
            );
        }
        let back = KeyPress {
            shift: true,
            ..press(" ")
        };
        assert_eq!(
            pdf_key(back, PdfFit::Width, at(500.0)),
            Some(PdfKey::Scroll(-630.0))
        );
        // Left and right turn whatever the scroll.
        assert_eq!(width("ArrowRight", at(500.0)), Some(PdfKey::Turn(true)));
        assert_eq!(width("ArrowLeft", at(500.0)), Some(PdfKey::Turn(false)));
    }

    #[test]
    fn a_fit_width_page_that_fits_the_window_just_turns() {
        let short = HostScroll {
            top: 0.0,
            client_height: 700.0,
            scroll_height: 700.0,
        };
        assert_eq!(
            pdf_key(press("PageDown"), PdfFit::Width, short),
            Some(PdfKey::Turn(true))
        );
        assert_eq!(
            pdf_key(press("PageUp"), PdfFit::Width, short),
            Some(PdfKey::Turn(false))
        );
        let unknown = HostScroll {
            top: f64::NAN,
            ..TALL
        };
        assert_eq!(
            pdf_key(press("PageDown"), PdfFit::Width, unknown),
            Some(PdfKey::Turn(true))
        );
    }

    #[test]
    fn pdf_scrolling_keeps_the_modifier_and_focus_rules() {
        let chord = KeyPress {
            ctrl: true,
            ..press("ArrowDown")
        };
        assert_eq!(pdf_key(chord, PdfFit::Width, TALL), None);
        let field = KeyPress {
            target: KeyTarget::Field,
            ..press("ArrowDown")
        };
        assert_eq!(pdf_key(field, PdfFit::Width, TALL), None);
        let control = KeyPress {
            target: KeyTarget::Control,
            ..press(" ")
        };
        assert_eq!(
            pdf_key(control, PdfFit::Width, TALL),
            None,
            "a button keeps Space"
        );
    }

    #[test]
    fn the_browsers_own_chords_are_left_alone() {
        for (ctrl, meta, alt) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            let chord = KeyPress {
                ctrl,
                meta,
                alt,
                ..press("ArrowRight")
            };
            assert_eq!(key_action(chord), None, "{ctrl} {meta} {alt}");
        }
    }

    #[test]
    fn a_focused_control_keeps_space_and_a_field_keeps_everything() {
        let on = |key, target| KeyPress {
            target,
            ..press(key)
        };
        assert_eq!(key_action(on(" ", KeyTarget::Control)), None);
        assert_eq!(
            key_action(on("ArrowRight", KeyTarget::Control)),
            Some(KeyAction::Next)
        );
        for k in [" ", "ArrowRight", "Escape"] {
            assert_eq!(key_action(on(k, KeyTarget::Field)), None, "{k}");
        }
    }

    #[test]
    fn progress_reads_as_a_whole_percent() {
        assert_eq!(percent_label(0.0), "0%");
        assert_eq!(percent_label(0.4279), "42%");
        assert_eq!(percent_label(1.0), "100%");
        assert_eq!(percent_label(7.0), "100%");
        assert_eq!(percent_label(-1.0), "0%");
        assert_eq!(percent_label(f64::NAN), "0%");
    }

    #[test]
    fn a_pdf_says_its_page_and_an_epub_only_its_percent() {
        assert_eq!(progress_label(0.25, Some((2, 12))), "Page 3 of 12 · 25%");
        assert_eq!(progress_label(0.25, None), "25%");
    }

    #[test]
    fn a_part_read_book_says_how_far() {
        assert_eq!(continue_label(0.0), None);
        assert_eq!(continue_label(f32::NAN), None);
        assert_eq!(
            continue_label(0.426).as_deref(),
            Some("Continue reading · 42%")
        );
        assert_eq!(
            continue_label(0.001).as_deref(),
            Some("Continue reading · 1%")
        );
        assert_eq!(
            continue_label(0.995).as_deref(),
            Some("Continue reading · 99%")
        );
    }

    #[test]
    fn only_the_end_of_the_book_marks_it_read() {
        assert!(f64::from(saved_fraction(0.9999, false)) < FINISHED);
        assert!((saved_fraction(0.5, false) - 0.5).abs() < f32::EPSILON);
        assert!((saved_fraction(0.1, true) - 1.0).abs() < f32::EPSILON);
        assert!((saved_fraction(f64::NAN, false)).abs() < f32::EPSILON);
    }

    /// V1391: a picked version opens as its own format; a locked one is
    /// closed even when the primary reads.
    #[test]
    fn a_picked_version_reads_as_its_own_format() {
        use pharos_client::api::Version;
        let epub = Book {
            format: BookFormat::Epub,
            author: "A".into(),
            page_count: 0,
        };
        let version = |id: &str, container: &str| Version {
            id: id.into(),
            container: container.into(),
            ..Version::default()
        };
        let versions = [
            version("", "epub"),
            version("pdf", "pdf"),
            version("kindle-locked", "azw3"),
            version("kindle", "epub"),
        ];
        let format = |v: &str| version_book(&epub, &versions, v).format;
        assert_eq!(format(""), BookFormat::Epub);
        assert_eq!(format("pdf"), BookFormat::Pdf);
        assert_eq!(format("kindle-locked"), BookFormat::Unreadable);
        assert_eq!(format("kindle"), BookFormat::Epub);
        assert_eq!(format("gone"), BookFormat::Epub);
        assert_eq!(version_book(&epub, &versions, "pdf").author, "A");
    }

    /// A kept EPUB opens offline-first unless the title page picked a
    /// version of another format, which is fetched instead.
    #[test]
    fn a_pick_of_another_format_passes_over_the_kept_copy() {
        use pharos_client::api::Version;
        let epub = Book {
            format: BookFormat::Epub,
            author: String::new(),
            page_count: 0,
        };
        let versions = [Version {
            id: "pdf".into(),
            container: "pdf".into(),
            ..Version::default()
        }];
        let serves = |kept, picked| kept_copy_serves(kept, &epub, &versions, picked);
        assert!(serves(BookFormat::Epub, ""), "nothing picked: kept first");
        assert!(serves(BookFormat::Epub, "gone"), "a gone pick: kept first");
        assert!(!serves(BookFormat::Epub, "pdf"), "a PDF pick is fetched");
        assert!(serves(BookFormat::Pdf, "pdf"), "the kept format picked");
    }

    /// A kept PDF of a book whose own file is an EPUB is fetched again as
    /// its PDF version, never as the EPUB.
    #[test]
    fn a_lost_kept_copy_is_fetched_in_its_own_format() {
        use pharos_client::api::Version;
        let book = Book {
            format: BookFormat::Epub,
            author: String::new(),
            page_count: 0,
        };
        let version = |id: &str, container: &str| Version {
            id: id.into(),
            container: container.into(),
            ..Version::default()
        };
        let versions = [version("", "epub"), version("pdf", "pdf")];
        let pick = |kept| version_for_format(&book, &versions, kept);
        assert_eq!(pick(BookFormat::Epub).as_deref(), Some(""));
        assert_eq!(pick(BookFormat::Pdf).as_deref(), Some("pdf"));
        assert_eq!(
            version_for_format(&book, &versions[..1], BookFormat::Pdf),
            None,
            "a format the server no longer offers is not the primary"
        );
    }

    #[test]
    fn the_title_page_offers_what_the_format_allows() {
        let book = |format| Book {
            format,
            author: String::new(),
            page_count: 0,
        };
        let at = |fraction| ReadPosition {
            locator: "epub1:1:0".into(),
            fraction,
            read_at_ms: 0,
        };
        assert_eq!(
            book_action(&book(BookFormat::Epub), None),
            BookAction::Read("Read".into())
        );
        assert_eq!(
            book_action(&book(BookFormat::Epub), Some(&at(0.0))),
            BookAction::Read("Read".into())
        );
        assert_eq!(
            book_action(&book(BookFormat::Epub), Some(&at(0.5))),
            BookAction::Read("Continue reading · 50%".into())
        );
        assert_eq!(
            book_action(&book(BookFormat::Pdf), Some(&at(0.5))),
            BookAction::Read("Continue reading · 50%".into())
        );
        assert_eq!(
            book_action(&book(BookFormat::Pdf), None),
            BookAction::Read("Read".into())
        );
        assert_eq!(
            book_action(&book(BookFormat::Comic), Some(&at(0.5))),
            BookAction::Read("Continue reading · 50%".into())
        );
        assert_eq!(
            book_action(&book(BookFormat::Comic), None),
            BookAction::Read("Read".into())
        );
        assert!(matches!(
            book_action(&book(BookFormat::Unreadable), Some(&at(0.5))),
            BookAction::Closed(_)
        ));
        assert_eq!(
            comic_href(ItemRef::Real(9), ""),
            "/Items/9/Download?pages=pictures&maxWidth=2400&maxHeight=3000"
        );
        assert_eq!(
            comic_href(ItemRef::Real(9), "cbz"),
            "/Items/9/Download?mediaSourceId=9-cbz&pages=pictures&maxWidth=2400&maxHeight=3000"
        );
        assert!(matches!(
            book_action(&book(BookFormat::Unreadable), None),
            BookAction::Closed(line) if line.contains("Kindle")
        ));
        assert_eq!(download_href(ItemRef::Real(9)), "/Items/9/Download");
        assert_eq!(version_href(ItemRef::Real(9), ""), "/Items/9/Download");
        assert_eq!(
            version_href(ItemRef::Real(9), "pdf"),
            "/Items/9/Download?mediaSourceId=9-pdf"
        );
        assert_eq!(
            version_href(ItemRef::Real(9), "a&b=c"),
            "/Items/9/Download?mediaSourceId=9-abc"
        );
    }

    #[test]
    fn only_a_quire_locator_is_restored() {
        assert_eq!(
            saved_locator("epub1:3:1200"),
            Some(Locator {
                spine: 3,
                offset: 1200
            })
        );
        assert_eq!(saved_locator("pdf1:3"), None);
        assert_eq!(saved_locator(""), None);
    }

    #[test]
    fn a_page_fits_the_window_or_its_width() {
        // A portrait page (aspect 0.5) in a 1280 x 800 window at ratio 1.
        let page = pdf_layout(1280.0, 800.0, 0.5, PdfFit::Page, 1.0);
        assert!((page.css_height - 800.0).abs() < 1e-9);
        assert!((page.css_width - 400.0).abs() < 1e-9);
        assert_eq!(page.render_height, 800);
        let width = pdf_layout(1280.0, 800.0, 0.5, PdfFit::Width, 1.0);
        assert!((width.css_width - 1280.0).abs() < 1e-9);
        assert!(
            (width.css_height - 2560.0).abs() < 1e-9,
            "taller than the window"
        );
        // A landscape page in a narrow window is limited by width.
        let wide = pdf_layout(400.0, 800.0, 2.0, PdfFit::Page, 1.0);
        assert!((wide.css_width - 400.0).abs() < 1e-9);
        assert!((wide.css_height - 200.0).abs() < 1e-9);
    }

    #[test]
    fn the_backing_store_follows_the_pixel_ratio_up_to_the_caps() {
        let at = |dpr| pdf_layout(1280.0, 800.0, 0.5, PdfFit::Page, dpr).render_height;
        assert_eq!(at(1.0), 800);
        assert_eq!(at(2.0), 1600);
        assert_eq!(
            at(3.0),
            1600,
            "a ratio of 3 is held to {PDF_MAX_PIXEL_RATIO}"
        );
        // Fit width on a tall page would need 5120 px; the side cap holds it.
        let tall = pdf_layout(1280.0, 800.0, 0.5, PdfFit::Width, 2.0);
        assert_eq!(tall.render_height, PDF_MAX_SIDE_PX);
        // A very wide page is drawn shorter so its width stays under the cap.
        let wide = pdf_layout(3000.0, 3000.0, 4.0, PdfFit::Width, 2.0);
        assert_eq!(wide.render_height, PDF_MAX_SIDE_PX / 4);
    }

    #[test]
    fn a_window_or_page_without_a_size_still_gets_a_pixel() {
        for (w, h, a, d) in [
            (0.0, 0.0, 0.0, 0.0),
            (f64::NAN, 100.0, f64::INFINITY, f64::NAN),
            (-5.0, -5.0, -1.0, -1.0),
        ] {
            let l = pdf_layout(w, h, a, PdfFit::Page, d);
            assert!(l.render_height >= 1, "{l:?}");
            assert!(l.css_width.is_finite() && l.css_height.is_finite(), "{l:?}");
        }
    }

    #[test]
    fn page_turns_stop_at_the_ends_and_only_the_next_page_is_drawn_ahead() {
        assert_eq!(turn_to(0, 3, true), Some(1));
        assert_eq!(turn_to(2, 3, true), None);
        assert_eq!(turn_to(0, 3, false), None);
        assert_eq!(turn_to(2, 3, false), Some(1));
        assert_eq!(turn_to(0, 0, true), None);
        assert_eq!(prerender_index(0, 3), Some(1));
        assert_eq!(prerender_index(2, 3), None, "nothing past the last page");
    }

    #[test]
    fn the_outer_thirds_turn_and_a_swipe_needs_forty_pixels() {
        assert_eq!(tap_action(0.1), Some(KeyAction::Prev));
        assert_eq!(tap_action(0.5), None);
        assert_eq!(tap_action(0.9), Some(KeyAction::Next));
        assert_eq!(swipe_action(-41.0), Some(KeyAction::Next));
        assert_eq!(swipe_action(41.0), Some(KeyAction::Prev));
        assert_eq!(swipe_action(-39.0), None);
        assert_eq!(swipe_action(f64::NAN), None);
    }

    #[test]
    fn a_pdf_position_is_its_page_and_restores_inside_the_book() {
        assert_eq!(pdf_locator(0), "pdf1:1");
        assert_eq!(pdf_locator(11), "pdf1:12");
        assert_eq!(pdf_saved_index("pdf1:12", 30), 11);
        assert_eq!(
            pdf_saved_index("pdf1:12", 5),
            4,
            "a shorter file holds at its end"
        );
        assert_eq!(pdf_saved_index("epub1:3:0", 30), 0);
        assert_eq!(pdf_saved_index("", 30), 0);
        assert_eq!(pdf_saved_index("pdf1:3", 0), 0);
        assert!((pdf_progress(1, 4) - 0.5).abs() < 1e-9);
        assert!((pdf_progress(3, 4) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn the_table_of_contents_flattens_in_reading_order() {
        let entry = |title: &str, spine: usize, children: Vec<TocEntry>| TocEntry {
            title: format!(" {title} "),
            target: Some(Target {
                spine,
                fragment: None,
            }),
            children,
        };
        let toc = vec![
            entry("One", 0, vec![entry("One A", 1, vec![])]),
            TocEntry {
                title: "Part".into(),
                target: None,
                children: vec![entry("Two", 2, vec![])],
            },
        ];
        let rows = flatten_toc(&toc);
        let shape: Vec<(usize, &str, Option<usize>)> = rows
            .iter()
            .map(|r| {
                (
                    r.depth,
                    r.title.as_str(),
                    r.target.as_ref().map(|t| t.spine),
                )
            })
            .collect();
        assert_eq!(
            shape,
            [
                (0, "One", Some(0)),
                (1, "One A", Some(1)),
                (0, "Part", None),
                (1, "Two", Some(2)),
            ]
        );
    }

    #[test]
    fn comic_pages_read_in_name_order_and_skip_non_pictures() {
        let names = [
            "page-0010.jpg",
            "page-0002.png",
            "notes.txt",
            "page-0001.png",
            "sub/",
            "page-0003.JPEG",
        ];
        let order: Vec<&str> = comic_page_order(&names)
            .into_iter()
            .map(|i| names[i])
            .collect();
        assert_eq!(
            order,
            [
                "page-0001.png",
                "page-0002.png",
                "page-0003.JPEG",
                "page-0010.jpg"
            ]
        );
        assert_eq!(comic_page_mime("a/page-0001.png"), Some("image/png"));
        assert_eq!(comic_page_mime("page-0002.jpg"), Some("image/jpeg"));
        assert_eq!(comic_page_mime("page-0002"), None);
        assert!(comic_page_order::<&str>(&[]).is_empty());
    }

    #[test]
    fn a_comic_page_that_cannot_be_decoded_says_so_and_is_not_landed_at() {
        assert_eq!(
            comic_page_settled(0, Some(3), 3, true, true),
            Some((true, String::new()))
        );
        assert_eq!(
            comic_page_settled(0, None, 3, true, true),
            Some((false, String::new()))
        );
        assert_eq!(
            comic_page_settled(4, Some(3), 3, true, false),
            Some((false, "Page 5 cannot be shown.".to_owned()))
        );
        assert_eq!(
            comic_page_settled(usize::MAX, None, 0, true, false),
            Some((false, format!("Page {} cannot be shown.", usize::MAX)))
        );
    }

    /// Rapid turns: going back asks for the foot in its turn; a load that
    /// lands after a later turn (forward, or back again) does not scroll, and
    /// an event for a picture the element has since replaced is ignored.
    #[test]
    fn only_the_current_turns_picture_lands_at_its_foot() {
        // Back (turn 5), then forward (turn 6) before the picture loaded.
        assert_eq!(
            comic_page_settled(2, Some(5), 6, true, true),
            Some((false, String::new()))
        );
        // Back twice (turns 5, 6): only turn 6's picture lands.
        assert_eq!(
            comic_page_settled(1, Some(6), 6, true, true),
            Some((true, String::new()))
        );
        // The earlier picture's load fires while the newer one is loading.
        assert_eq!(comic_page_settled(1, Some(6), 6, false, true), None);
        assert_eq!(comic_page_settled(1, Some(6), 6, false, false), None);
    }

    #[test]
    fn search_ignores_case_and_counts_utf16_offsets() {
        let text = "😀 Synthetic words. More synthetic WORDS here.";
        let hits = find_in_text(text, &search_query("  words "), 10);
        assert_eq!(hits.len(), 2);
        // The emoji takes two units, the space one.
        assert_eq!(hits[0].offset, 13);
        assert!(hits[1].snippet.contains("WORDS"));
        assert!(find_in_text(text, &search_query(""), 10).is_empty());
        assert!(find_in_text(text, &search_query("absent"), 10).is_empty());
    }

    #[test]
    fn search_stops_at_its_cap_and_snippets_are_one_line() {
        let text = "ab\nab ".repeat(500);
        let hits = find_in_text(&text, &search_query("ab"), 200);
        assert_eq!(hits.len(), 200);
        assert!(hits.iter().all(|h| !h.snippet.contains('\n')));
        assert!(hits[150].snippet.starts_with('…'));
        assert_eq!(find_in_text("aaaa", &search_query("aa"), 10).len(), 2);
        assert_eq!(search_summary(0, false), "No matches in this book.");
        assert!(search_summary(200, true).starts_with("The first 200"));
    }

    /// Cherokee small and capital letters match each other either way
    /// round, though the fold lands on the small letter where Unicode's
    /// table lands on the capital.
    #[test]
    fn cherokee_matches_across_case() {
        let found = |text: &str, query: &str| find_in_text(text, &search_query(query), 10).len();
        assert_eq!(search_query("Ꭰ"), vec!['ꭰ']);
        assert_eq!(search_query("ꭰ"), vec!['ꭰ']);
        assert_eq!(found("ᏣᎳᎩ", "ꮳꮃꭹ"), 1);
        assert_eq!(found("ꮳꮃꭹ", "ᏣᎳᎩ"), 1);
        assert_eq!(found("ᏣᎳᎩ", "ᏣᎳᎪ"), 0);
    }

    /// Dotless 'ı' folds to itself, as the Unicode table has it: it does not
    /// match 'i' or 'I', while 'İ' still matches 'i' and 'I' matches 'i'.
    #[test]
    fn dotless_i_is_not_i() {
        let found = |text: &str, query: &str| find_in_text(text, &search_query(query), 10).len();
        assert_eq!(found("kitap", "kıtap"), 0);
        assert_eq!(found("kıtap", "kitap"), 0);
        assert_eq!(found("KITAP", "kıtap"), 0);
        assert_eq!(found("kıtap", "kıtap"), 1);
        assert_eq!(found("İstanbul", "istanbul"), 1);
        assert_eq!(found("ISTANBUL", "istanbul"), 1);
        assert_eq!(search_query("ı"), vec!['ı']);
    }

    #[test]
    fn search_folds_final_sigma_and_length_changing_letters() {
        let offsets = |text: &str, query: &str| -> Vec<u32> {
            find_in_text(text, &search_query(query), 10)
                .iter()
                .map(|h| h.offset)
                .collect()
        };
        for query in ["λόγος", "ΛΌΓΟΣ", "λόγοσ"] {
            assert_eq!(offsets("λόγος ΛΌΓΟΣ λόγοσ", query), [0, 6, 12], "{query}");
        }
        // "ß" matches "SS" and the reverse; offsets stay the text's own.
        assert_eq!(offsets("😀 Straße STRASSE STRAẞE", "strasse"), [3, 10, 18]);
        assert_eq!(offsets("Straße words", "WORDS"), [7]);
        // Both halves of a folded "ß" are one match.
        assert_eq!(offsets("aß b", "s"), [1]);
        assert_eq!(offsets("İİ İstanbul", "istanbul"), [3]);
    }

    #[test]
    fn a_cleared_search_overtakes_the_one_running() {
        let run = SearchRun::default();
        let (first, wanted) = run.start("words");
        assert!(!wanted.is_empty() && run.is_current(first));
        let (second, wanted) = run.start("  ");
        assert!(wanted.is_empty());
        assert!(!run.is_current(first) && run.is_current(second));
    }

    #[test]
    fn a_place_is_named_by_its_chapter_page_or_time() {
        use super::super::annotate::Spot;
        let row = |title: &str, spine| TocRow {
            depth: 0,
            title: title.into(),
            target: Some(Target {
                spine,
                fragment: None,
            }),
        };
        let toc = vec![row("One", 1), row("One again", 1), row("Two", 4)];
        assert_eq!(chapter_of(&toc, 0), None);
        assert_eq!(chapter_of(&toc, 2), Some("One"));
        assert_eq!(chapter_of(&toc, 9), Some("Two"));
        let text = |spine| Spot::Text(Locator { spine, offset: 0 });
        assert_eq!(place_label(text(3), &toc), "One");
        assert_eq!(place_label(text(0), &toc), "Section 1");
        assert_eq!(
            place_label(Spot::Page(PageLocator::new(7).unwrap()), &[]),
            "Page 7"
        );
        assert_eq!(place_label(Spot::Time(61_000), &[]), "1:01");
        assert_eq!(place_label(Spot::Kobo, &[]), "From the Kobo");
    }
}
