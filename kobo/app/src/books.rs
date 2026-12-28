//! Books as plain values: the listing, the download address, which files this
//! reader can open, and the record of what is downloaded. Nothing here touches
//! the runtime, so all of it is tested on the host.
//!
//! Pharos serves books through the same Jellyfin-compatible API as music. Its
//! OPDS catalogue wants HTTP Basic with an e-reader password, which this app
//! never holds; the Quick Connect token it does hold works on `/Items`.

use crate::api::{query_escape, Account, PAGE};
use crate::filters::Narrow;
use crate::place_sync::Ledger;
use crate::sync;
use kobo_json::{ObjectBuilder, Value};
use kobo_read::Memory;

/// The store key of the downloaded-books record.
pub const KEY: &str = "books-v1";
/// The most a book read whole into memory may be: text, Markdown and web
/// pages are parsed in one piece, on a reader shared with the stock software.
pub const MAX_BYTES: usize = kobo_sdk::MAX_SHELF_DOWNLOAD;
/// The most an EPUB may be. It is read off the card a part at a time, so the
/// only bound is the largest file Cobalt's shelf holds: one byte under 4 GiB.
pub const MAX_EPUB_BYTES: usize = 4_294_967_295;
/// [`MAX_BYTES`] in the words the reader shows.
pub const TOO_BIG: &str = "This book is over the 64 MB limit.";
/// [`MAX_EPUB_BYTES`] in the words the reader shows.
pub const EPUB_TOO_BIG: &str = "This book is over the 4 GB limit.";
/// How much of a book one request fetches.
pub const CHUNK: u32 = 256 * 1024;
/// How much more of a book must arrive before the progress shown moves. Each
/// new screen costs a panel update on the main thread (B1472), so a download
/// of 256 KiB pieces is drawn once per megabyte, not once per piece.
pub const PROGRESS_STEP: u64 = 1024 * 1024;
/// Downloaded books kept at once, so the record below stays small.
pub const MAX_DOWNLOADED: usize = 64;
/// The largest a reading position may be and still be kept.
pub const MAX_MEMORY: usize = 16 * 1024;
/// The largest the whole downloaded-books record may be.
const RECORD_LIMIT: usize = 192 * 1024;

/// What this reader can do with a book's file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Support {
    /// Opens, saved under this extension.
    Reads(Kind),
    /// Does not open; the words say why.
    Cannot(&'static str),
}

/// The formats `kobo-doc` reads that Pharos serves.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Epub,
    Text,
    Markdown,
    Html,
    /// A book of page pictures (CBZ): how a PDF arrives, drawn by Pharos for
    /// this panel (V1461).
    Pages,
}

impl Kind {
    /// The largest file of this kind the reader opens.
    #[must_use]
    pub const fn max_bytes(self) -> usize {
        match self {
            Self::Epub | Self::Pages => MAX_EPUB_BYTES,
            Self::Text | Self::Markdown | Self::Html => MAX_BYTES,
        }
    }

    /// [`Self::max_bytes`] in the words the reader shows.
    #[must_use]
    pub const fn too_big(self) -> &'static str {
        match self {
            Self::Epub | Self::Pages => EPUB_TOO_BIG,
            Self::Text | Self::Markdown | Self::Html => TOO_BIG,
        }
    }

    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Epub => "epub",
            Self::Text => "txt",
            Self::Markdown => "md",
            Self::Html => "html",
            Self::Pages => "cbz",
        }
    }
}

/// Why a CBR comic does not open: the server has no RAR reader (R7).
pub const CBR_CANNOT: &str =
    "This comic is a CBR, which Pharos can't open. A CBZ copy of it would open.";

/// Which readable kind the item's `Path` names. Pharos hands a Kindle book
/// over as the EPUB it converted, and `Path` says so, so those read as EPUB.
/// Pharos never converts KFX, so a KFX book would arrive as itself.
#[must_use]
pub fn support(path: &str) -> Support {
    let extension = path
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "epub" | "azw" | "azw3" | "mobi" => Support::Reads(Kind::Epub),
        "kfx" => Support::Cannot("This reader can't open KFX Kindle books yet."),
        "txt" => Support::Reads(Kind::Text),
        "md" | "markdown" => Support::Reads(Kind::Markdown),
        "htm" | "html" | "xhtml" => Support::Reads(Kind::Html),
        // A PDF or a comic is asked for as pictures of its pages, drawn by
        // the server for this panel (ADR-0144; comics since spec 051 FR-501).
        "pdf" | "cbz" | "cbt" | "cb7" => Support::Reads(Kind::Pages),
        "cbr" => Support::Cannot(CBR_CANNOT),
        _ => Support::Cannot("This reader can't open this kind of book yet."),
    }
}

/// Whether `path` names a Kindle book Pharos converts.
#[must_use]
pub fn is_kindle(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, extension)| {
        ["azw", "azw3", "mobi"]
            .iter()
            .any(|kindle| extension.eq_ignore_ascii_case(kindle))
    })
}

/// Whether downloaded bytes are what `kind` promised. An EPUB is a zip; a
/// Kindle book Pharos could not convert arrives as itself, and the parser
/// would take those bytes for prose and show garbage.
#[must_use]
pub fn is_what_it_claims(kind: Kind, bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && (!matches!(kind, Kind::Epub | Kind::Pages) || bytes.starts_with(b"PK\x03\x04"))
}

/// One book in the listing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Book {
    pub id: String,
    pub title: String,
    /// Empty when Pharos sent no author.
    pub author: String,
    pub support: Support,
    /// Whether the file is a Kindle book, which Pharos hands over as an EPUB
    /// only when it could convert it.
    pub kindle: bool,
    /// Pharos's tag for the cover, present only when there is a cover to
    /// fetch.
    pub image_tag: Option<String>,
    /// The description, as plain text; empty when Pharos sent none.
    pub overview: String,
}

impl crate::shelf::Item for Book {
    fn id(&self) -> &str {
        &self.id
    }

    fn image_tag(&self) -> Option<&str> {
        self.image_tag.as_deref()
    }

    fn sort_name(&self) -> &str {
        &self.title
    }
}

impl Book {
    /// The name of the book's file on the shelf, or `None` when its id could
    /// not be used as one or the book cannot be read.
    #[must_use]
    pub fn file(&self) -> Option<String> {
        let Support::Reads(kind) = self.support else {
            return None;
        };
        let name = format!("book-{}.{}", self.id.to_ascii_lowercase(), kind.extension());
        kobo_sdk::is_valid_key(&name).then_some(name)
    }
}

/// A page of the listing and how many books there are in all.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BookPage {
    pub books: Vec<Book>,
    pub total: usize,
}

/// Books in every library the user can see, narrowed and ordered by
/// `narrow` (V1451). `People` carries the author, `Path` the file's extension
/// and `Overview` the description. Books no client can open, a Kindle book
/// locked with DRM among them, are always left out (V1449). Only downloaded
/// books are `downloaded`, the ids of the books on this reader.
#[must_use]
pub fn list_url(
    server: &str,
    account: &Account,
    start: usize,
    narrow: &Narrow,
    downloaded: &[&str],
) -> String {
    let ids = if narrow.downloaded {
        let ids: Vec<String> = downloaded.iter().map(|id| query_escape(id)).collect();
        format!("&Ids={}", ids.join(","))
    } else {
        String::new()
    };
    format!(
        "{server}/Users/{}/Items?IncludeItemTypes=Book&Recursive=true&{}\
         &Fields=Path,People,Overview{ids}&StartIndex={start}&Limit={PAGE}",
        query_escape(&account.user_id),
        narrow.query(),
    )
}

/// The books named by `ids`, with what [`list_url`] asks for of each.
#[must_use]
pub fn by_ids_url(server: &str, account: &Account, ids: &[&str]) -> String {
    let ids: Vec<String> = ids.iter().map(|id| query_escape(id)).collect();
    format!(
        "{server}/Users/{}/Items?Ids={}&Fields=Path,People,Overview",
        query_escape(&account.user_id),
        ids.join(",")
    )
}

/// The book's file. The runtime fetches it in pieces, with the account's
/// header on each.
#[must_use]
pub fn download_url(server: &str, book: &str) -> String {
    format!("{server}/Items/{}/Download", query_escape(book))
}

/// The place Pharos keeps for a book: read with GET, told with POST.
#[must_use]
pub fn place_url(server: &str, book: &str) -> String {
    format!("{server}/Items/{}/ReadPosition", query_escape(book))
}

/// A PDF's pages drawn by Pharos as pictures fitting a `width` x `height`
/// panel, in grey throughout when the panel shows no colour (V1460). Fetched
/// in pieces like [`download_url`]; each piece names the same box, so each
/// is cut from the one copy the server drew.
#[must_use]
pub fn pages_url(server: &str, book: &str, width: u32, height: u32, colour: bool) -> String {
    let grey = if colour { "" } else { "&grey=true" };
    format!(
        "{}?pages=pictures&maxWidth={width}&maxHeight={height}{grey}",
        download_url(server, book)
    )
}

/// The book's first pages as plain text, with the account's header.
#[must_use]
pub fn opening_url(server: &str, book: &str) -> String {
    format!("{server}/Items/{}/Opening", query_escape(book))
}

fn author_of(item: &Value) -> String {
    let named = |value: &Value| {
        value
            .get("Name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
    };
    let authors: Vec<String> = item
        .get("People")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|person| person.get("Type").and_then(Value::as_str) == Some("Author"))
        .filter_map(named)
        .collect();
    if authors.is_empty() {
        item.get("AlbumArtist")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    } else {
        authors.join(", ")
    }
}

/// A page of `Items`. Rows without an id are dropped; a missing name reads as
/// "Untitled" so a row is never blank.
#[must_use]
pub fn parse_page(bytes: &[u8]) -> Option<BookPage> {
    let reply = kobo_json::parse(std::str::from_utf8(bytes).ok()?).ok()?;
    let items = reply.get("Items").and_then(Value::as_array)?;
    let books: Vec<Book> = items
        .iter()
        .filter_map(|item| {
            Some(Book {
                id: item.get("Id").and_then(Value::as_str)?.to_owned(),
                title: item
                    .get("Name")
                    .and_then(Value::as_str)
                    .unwrap_or("Untitled")
                    .to_owned(),
                author: author_of(item),
                support: support(item.get("Path").and_then(Value::as_str).unwrap_or_default()),
                kindle: is_kindle(item.get("Path").and_then(Value::as_str).unwrap_or_default()),
                image_tag: item
                    .get("ImageTags")
                    .and_then(|tags| tags.get("Primary"))
                    .and_then(Value::as_str)
                    .filter(|tag| !tag.is_empty())
                    .map(str::to_owned),
                overview: item
                    .get("Overview")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_owned(),
            })
        })
        .collect();
    let total = reply
        .get("TotalRecordCount")
        .and_then(Value::as_i64)
        .and_then(|total| usize::try_from(total).ok())
        .unwrap_or(books.len());
    Some(BookPage { books, total })
}

/// What to do after one piece of a download arrives.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Piece {
    /// A full piece came: ask for the next.
    More,
    /// A short piece came: the file is whole.
    Whole,
    /// The file is past what the reader can hold.
    TooBig,
}

/// A piece is full when the file may go on. A file that is an exact multiple
/// of the piece size ends with an empty piece, which the runtime reports as
/// the end of the file.
#[must_use]
pub fn after_piece(kind: Kind, received_before: usize, piece: usize) -> Piece {
    let total = received_before.saturating_add(piece);
    if piece > CHUNK as usize || total > kind.max_bytes() {
        Piece::TooBig
    } else if piece == CHUNK as usize {
        Piece::More
    } else {
        Piece::Whole
    }
}

/// A downloaded book: which file, how big it should be, and where the reader
/// stopped (`kobo_read::Memory`, encoded).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Saved {
    pub id: String,
    pub file: String,
    pub size: usize,
    pub memory: String,
    /// The account whose bookmarks, highlights and notes `memory` holds (its
    /// user id), so another account signed in on this reader neither sees
    /// them nor syncs them into its own (V1589). Empty for a record written
    /// before marks were kept with the account: whose those marks are is
    /// not known, so they are no account's.
    pub owner: String,
    /// The memory holding marks of no account on record, as it was when an
    /// account first saved its own over it (V1589). Kept so the marks,
    /// which are nowhere else, are not lost: never shown, synced or given to
    /// the reader, and every later save carries it forward untouched. Empty
    /// when there is none.
    pub aside: String,
}

impl Saved {
    /// Whether the marks in `memory` are `user`'s to show and sync: made by
    /// that account. Marks of no account on record (a download from before
    /// marks were kept with the account) are never any account's: on a
    /// shared reader the next to open the book would otherwise take them
    /// and push them into its own.
    #[must_use]
    pub fn marks_are(&self, user: &str) -> bool {
        !self.owner.is_empty() && self.owner == user
    }

    /// Replaces the memory with `owner`'s, first setting aside one that
    /// holds marks of no account on record.
    fn put(&mut self, memory: String, owner: &str) {
        if self.owner.is_empty()
            && !owner.is_empty()
            && self.aside.is_empty()
            && !sync::device_marks(&Memory::decode(self.memory.as_bytes())).is_empty()
        {
            self.aside = std::mem::take(&mut self.memory);
        }
        self.memory = memory;
        owner.clone_into(&mut self.owner);
    }
}

/// Every downloaded book, as kept across restarts.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Shelf {
    pub saved: Vec<Saved>,
    /// Places to tell Pharos again, and what was answered about each book.
    pub places: Ledger,
}

impl Shelf {
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&Saved> {
        self.saved.iter().find(|saved| saved.id == id)
    }

    /// Adds a book, replacing an earlier download of the same one and keeping
    /// where the reader had stopped. Refuses past [`MAX_DOWNLOADED`].
    pub fn insert(&mut self, mut saved: Saved) -> bool {
        if let Some(old) = self.saved.iter_mut().find(|old| old.id == saved.id) {
            // Kept even for another file: the marks in it are nowhere else.
            saved.aside.clone_from(&old.aside);
            if old.file == saved.file {
                saved.memory.clone_from(&old.memory);
                saved.owner.clone_from(&old.owner);
            }
            *old = saved;
            true
        } else if self.saved.len() < MAX_DOWNLOADED {
            self.saved.push(saved);
            true
        } else {
            false
        }
    }

    pub fn remove(&mut self, file: &str) {
        self.saved.retain(|saved| saved.file != file);
    }

    /// Keeps where the reader stopped, with `owner`'s marks, and moves the
    /// book to the end, where the most recently read one is (V1445).
    /// `false`, with the book left as it was, when it is not here or the
    /// memory passes [`MAX_MEMORY`]: the memory kept before, and its marks,
    /// stay, never an empty one that a sync would take as every mark
    /// deleted (V1589).
    pub fn remember(&mut self, id: &str, memory: String, owner: &str) -> bool {
        if memory.len() > MAX_MEMORY {
            return false;
        }
        let Some(at) = self.saved.iter().position(|saved| saved.id == id) else {
            return false;
        };
        let mut saved = self.saved.remove(at);
        saved.put(memory, owner);
        self.saved.push(saved);
        true
    }

    /// Puts `memory` in for book `id` where it stands, without moving it
    /// among the recently read: a sync changed its marks, not its reading.
    /// `false` when the book is not here or the memory is too big to keep.
    pub fn set_memory(&mut self, id: &str, memory: String, owner: &str) -> bool {
        if memory.len() > MAX_MEMORY {
            return false;
        }
        match self.saved.iter_mut().find(|saved| saved.id == id) {
            Some(saved) => {
                saved.put(memory, owner);
                true
            }
            None => false,
        }
    }

    /// The books opened on this reader, the most recently read first. A book
    /// downloaded and never opened has no place kept, and is not one.
    pub fn recent(&self) -> impl Iterator<Item = &Saved> {
        self.saved
            .iter()
            .rev()
            .filter(|saved| !saved.memory.is_empty())
    }

    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let books = self
            .saved
            .iter()
            .map(|saved| {
                let record = ObjectBuilder::new()
                    .set("id", saved.id.as_str())
                    .set("file", saved.file.as_str())
                    .set("size", saved.size.to_string())
                    .set("memory", saved.memory.as_str())
                    .set("owner", saved.owner.as_str());
                // Left out when there is none, so such a record reads as before.
                if saved.aside.is_empty() {
                    record.build()
                } else {
                    record.set("aside", saved.aside.as_str()).build()
                }
            })
            .collect();
        ObjectBuilder::new()
            .set("version", "1")
            .set("books", Value::Array(books))
            .set("places", self.places.to_value())
            .build()
            .to_json()
            .into_bytes()
    }

    /// `None` for a record this app cannot trust. The caller then leaves the
    /// stored one alone rather than writing an empty shelf over it.
    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > RECORD_LIMIT {
            return None;
        }
        let record = kobo_json::parse(std::str::from_utf8(bytes).ok()?).ok()?;
        if record.get("version").and_then(Value::as_str) != Some("1") {
            return None;
        }
        let books = record.get("books").and_then(Value::as_array)?;
        if books.len() > MAX_DOWNLOADED {
            return None;
        }
        let mut shelf = Self::default();
        if let Some(places) = record.get("places") {
            shelf.places = Ledger::from_value(places);
        }
        for book in books {
            let text = |key: &str| book.get(key).and_then(Value::as_str);
            let saved = Saved {
                id: text("id")?.to_owned(),
                file: text("file")?.to_owned(),
                size: text("size")?.parse().ok()?,
                memory: text("memory")?.to_owned(),
                owner: text("owner").unwrap_or_default().to_owned(),
                aside: text("aside").unwrap_or_default().to_owned(),
            };
            if !kobo_sdk::is_valid_key(&saved.file)
                || saved.size == 0
                || saved.size > MAX_EPUB_BYTES
            {
                return None;
            }
            if !shelf.insert(saved) {
                return None;
            }
        }
        Some(shelf)
    }

    /// Whether the encoded record fits where it is kept.
    #[must_use]
    pub fn fits(&self) -> bool {
        self.encode().len() <= RECORD_LIMIT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account() -> Account {
        Account {
            user_id: "u1".to_owned(),
            token: "t0k".to_owned(),
        }
    }

    fn book(id: &str, path: &str) -> Book {
        Book {
            id: id.to_owned(),
            title: "Book One".to_owned(),
            author: "Author A".to_owned(),
            support: support(path),
            kindle: is_kindle(path),
            image_tag: None,
            overview: String::new(),
        }
    }

    fn saved(id: &str, memory: &str) -> Saved {
        Saved {
            id: id.to_owned(),
            file: format!("book-{id}.epub"),
            size: 10,
            memory: memory.to_owned(),
            owner: String::new(),
            aside: String::new(),
        }
    }

    #[test]
    fn the_listing_asks_for_books_by_name_with_authors_and_paths() {
        let url = list_url("https://p.test", &account(), 50, &Narrow::default(), &[]);
        assert!(url.starts_with("https://p.test/Users/u1/Items?"));
        assert!(url.contains("IncludeItemTypes=Book"));
        assert!(
            url.contains("&IsReadable=true"),
            "locked books are left out"
        );
        assert!(url.contains("SortBy=SortName&SortOrder=Ascending"));
        assert!(url.contains("Fields=Path,People,Overview"));
        assert!(url.contains("StartIndex=50&Limit=50"));
    }

    #[test]
    fn a_narrowed_listing_carries_its_filters_and_downloaded_ids() {
        let narrow = Narrow {
            downloaded: true,
            read: crate::filters::ReadState::Unread,
            ..Narrow::default()
        };
        let url = list_url("https://p.test", &account(), 0, &narrow, &["b1", "b 2"]);
        assert!(url.contains("&IsReadable=true&IsPlayed=false&"), "{url}");
        assert!(url.contains("&Ids=b1,b%202&"), "{url}");
        let all = list_url("https://p.test", &account(), 0, &Narrow::default(), &["b1"]);
        assert!(!all.contains("Ids="), "only Downloaded names ids: {all}");
    }

    #[test]
    fn the_download_is_the_items_file_and_carries_no_token() {
        assert_eq!(
            download_url("https://p.test", "ab12"),
            "https://p.test/Items/ab12/Download"
        );
        assert_eq!(
            download_url("https://p.test", "a/b"),
            "https://p.test/Items/a%2Fb/Download"
        );
    }

    #[test]
    fn the_opening_is_the_items_first_pages_and_carries_no_token() {
        assert_eq!(
            opening_url("https://p.test", "ab12"),
            "https://p.test/Items/ab12/Opening"
        );
        assert_eq!(
            opening_url("https://p.test", "a/b"),
            "https://p.test/Items/a%2Fb/Opening"
        );
    }

    #[test]
    fn epubs_kindle_conversions_pdfs_and_comics_read_and_a_cbr_says_why_not() {
        assert_eq!(support("/b/Book One.EPUB"), Support::Reads(Kind::Epub));
        assert_eq!(support("/b/Book One.azw3"), Support::Reads(Kind::Epub));
        assert_eq!(
            support("/b/Book One.kfx"),
            Support::Cannot("This reader can't open KFX Kindle books yet.")
        );
        assert_eq!(support("/b/notes.txt"), Support::Reads(Kind::Text));
        assert_eq!(support("/b/notes.md"), Support::Reads(Kind::Markdown));
        assert_eq!(support("/b/page.xhtml"), Support::Reads(Kind::Html));
        assert_eq!(support("/b/Book One.PDF"), Support::Reads(Kind::Pages));
        assert_eq!(Kind::Pages.extension(), "cbz");
        assert_eq!(support("/b/Comic One.cbz"), Support::Reads(Kind::Pages));
        assert_eq!(support("/b/Comic One.CBT"), Support::Reads(Kind::Pages));
        assert_eq!(support("/b/Comic One.cb7"), Support::Reads(Kind::Pages));
        assert_eq!(support("/b/Comic One.cbr"), Support::Cannot(CBR_CANNOT));
        assert!(matches!(support(""), Support::Cannot(_)));
        assert!(matches!(support("/b/no-extension"), Support::Cannot(_)));
    }

    #[test]
    fn only_a_zip_is_an_epub_and_nothing_empty_is_a_book() {
        assert!(is_what_it_claims(Kind::Epub, b"PK\x03\x04rest"));
        assert!(!is_what_it_claims(Kind::Epub, b"%PDF-1.7"));
        assert!(!is_what_it_claims(Kind::Epub, b""));
        assert!(is_what_it_claims(Kind::Text, b"Some prose."));
        assert!(!is_what_it_claims(Kind::Text, b""));
        // A PDF the server did not draw would arrive as itself.
        assert!(is_what_it_claims(Kind::Pages, b"PK\x03\x04rest"));
        assert!(!is_what_it_claims(Kind::Pages, b"%PDF-1.7"));
    }

    #[test]
    fn a_pdf_is_asked_for_as_pages_drawn_for_the_panel() {
        assert_eq!(
            pages_url("https://p.test", "ab12", 1264, 1680, true),
            "https://p.test/Items/ab12/Download?pages=pictures&maxWidth=1264&maxHeight=1680"
        );
        assert_eq!(
            pages_url("https://p.test", "a/b", 1072, 1448, false),
            "https://p.test/Items/a%2Fb/Download?pages=pictures&maxWidth=1072&maxHeight=1448&grey=true"
        );
    }

    #[test]
    fn a_readable_book_gets_a_valid_shelf_name_and_others_get_none() {
        assert_eq!(
            book("AB12", "/b/x.epub").file().as_deref(),
            Some("book-ab12.epub")
        );
        assert_eq!(
            book("ab12", "/b/x.txt").file().as_deref(),
            Some("book-ab12.txt")
        );
        assert_eq!(book("ab12", "/b/x.cbr").file(), None);
        assert_eq!(
            book("ab12", "/b/x.pdf").file().as_deref(),
            Some("book-ab12.cbz")
        );
        assert_eq!(book("../x", "/b/x.epub").file(), None);
        assert_eq!(book(&"a".repeat(80), "/b/x.epub").file(), None);
    }

    #[test]
    fn a_page_reads_authors_paths_and_totals_and_drops_rows_without_ids() {
        let bytes = br#"{"Items":[
            {"Id":"a","Name":"Book One","Path":"/b/one.epub",
             "ImageTags":{"Primary":"c0"},
             "People":[{"Name":"Editor E","Type":"Editor"},
                       {"Name":"Author A","Type":"Author"},
                       {"Name":"Author B","Type":"Author"}]},
            {"Id":"b","Path":"/b/two.cbr","AlbumArtist":"Author C",
             "ImageTags":{"Primary":""}},
            {"Name":"no id"}
        ],"TotalRecordCount":120}"#;
        let page = parse_page(bytes).unwrap_or_default();
        assert_eq!(page.total, 120);
        assert_eq!(page.books.len(), 2);
        assert_eq!(page.books[0].title, "Book One");
        assert_eq!(page.books[0].author, "Author A, Author B");
        assert_eq!(page.books[0].support, Support::Reads(Kind::Epub));
        assert_eq!(page.books[1].title, "Untitled");
        assert_eq!(page.books[1].author, "Author C");
        assert!(matches!(page.books[1].support, Support::Cannot(_)));
        assert_eq!(page.books[0].image_tag.as_deref(), Some("c0"));
        assert_eq!(page.books[1].image_tag, None, "an empty tag is no cover");
        assert_eq!(parse_page(b"not json"), None);
    }

    #[test]
    fn a_page_reads_each_book_s_description() {
        let bytes = br#"{"Items":[
            {"Id":"a","Name":"Book One","Path":"/b/one.epub","Overview":"  A tale.\n"},
            {"Id":"b","Name":"Book Two","Path":"/b/two.epub"}
        ],"TotalRecordCount":2}"#;
        let page = parse_page(bytes).unwrap_or_default();
        assert_eq!(page.books[0].overview, "A tale.");
        assert_eq!(page.books[1].overview, "", "no description is empty");
    }

    #[test]
    fn a_download_goes_on_while_pieces_are_full_and_stops_at_the_limit() {
        let chunk = CHUNK as usize;
        let text = Kind::Text;
        assert_eq!(after_piece(text, 0, chunk), Piece::More);
        assert_eq!(after_piece(text, chunk, 10), Piece::Whole);
        assert_eq!(after_piece(text, chunk, 0), Piece::Whole);
        assert_eq!(after_piece(text, MAX_BYTES - chunk, chunk), Piece::More);
        assert_eq!(after_piece(text, MAX_BYTES, 1), Piece::TooBig);
        assert_eq!(MAX_BYTES, 64 * 1024 * 1024, "TOO_BIG names this size");
        assert_eq!(after_piece(text, 0, chunk + 1), Piece::TooBig);
    }

    #[test]
    fn an_epub_is_bounded_by_the_shelf_not_by_memory() {
        let epub = Kind::Epub;
        assert_eq!(after_piece(epub, MAX_BYTES, 1), Piece::Whole);
        assert_eq!(after_piece(epub, MAX_EPUB_BYTES, 1), Piece::TooBig);
        assert_eq!(
            u64::try_from(MAX_EPUB_BYTES),
            Ok(kobo_sdk::MAX_SHELF_BLOB_BYTES),
            "the largest blob the shelf takes"
        );
    }

    #[test]
    fn the_record_round_trips_and_junk_is_refused() {
        let mut shelf = Shelf::default();
        assert!(shelf.insert(saved("a", "at 2\n")));
        assert!(shelf.insert(saved("b", "")));
        assert_eq!(Shelf::decode(&shelf.encode()), Some(shelf.clone()));
        assert_eq!(Shelf::decode(b"{}"), None);
        assert_eq!(Shelf::decode(b"not json"), None);
        let future = String::from_utf8(shelf.encode())
            .unwrap_or_default()
            .replace("\"version\":\"1\"", "\"version\":\"99\"");
        assert_eq!(Shelf::decode(future.as_bytes()), None);
        let escaped = String::from_utf8(shelf.encode())
            .unwrap_or_default()
            .replace("book-a.epub", "../a.epub");
        assert_eq!(Shelf::decode(escaped.as_bytes()), None);
    }

    #[test]
    fn downloading_again_keeps_the_place_and_the_shelf_has_a_limit() {
        let mut shelf = Shelf::default();
        assert!(shelf.insert(saved("a", "at 2\n")));
        assert!(shelf.insert(Saved {
            size: 20,
            memory: String::new(),
            ..saved("a", "")
        }));
        assert_eq!(shelf.saved.len(), 1);
        assert_eq!(
            shelf.get("a").map(|saved| saved.memory.as_str()),
            Some("at 2\n")
        );
        assert_eq!(shelf.get("a").map(|saved| saved.size), Some(20));
        for index in 0..MAX_DOWNLOADED {
            let _ = shelf.insert(saved(&format!("x{index}"), ""));
        }
        assert_eq!(shelf.saved.len(), MAX_DOWNLOADED);
        assert!(!shelf.insert(saved("one-too-many", "")));
        assert!(shelf.fits());
    }

    /// V1589: the marks kept with a book name the account that made them,
    /// across a restart; a record from before reads as no account's, and
    /// so is not any account's to show or sync.
    #[test]
    fn a_books_marks_name_their_account() {
        let mut shelf = Shelf::default();
        assert!(shelf.insert(saved("a", "")));
        shelf.remember("a", "at 1\nmark 4\n".to_owned(), "u1");
        let back = Shelf::decode(&shelf.encode()).unwrap_or_default();
        let a = back.get("a").cloned().unwrap_or_else(|| saved("x", ""));
        assert_eq!(a.owner, "u1");
        assert!(a.marks_are("u1") && !a.marks_are("u2"));
        assert!(shelf.set_memory("a", "at 1\n".to_owned(), "u2"));
        assert_eq!(shelf.get("a").map(|s| s.owner.as_str()), Some("u2"));
        let old = String::from_utf8(shelf.encode())
            .unwrap_or_default()
            .replace(",\"owner\":\"u2\"", "");
        let old = Shelf::decode(old.as_bytes()).unwrap_or_default();
        assert!(old
            .get("a")
            .is_some_and(|s| s.owner.is_empty() && !s.marks_are("u9") && !s.marks_are("")));
    }

    /// V1589: marks of no account on record are set aside by the first
    /// account to save over them, and every later save, restart and download
    /// again carries them; a record from before has nothing aside.
    #[test]
    fn ownerless_marks_are_set_aside_and_carried_forward() {
        let mut shelf = Shelf::default();
        assert!(shelf.insert(saved("a", "at 1\nmark 4\n")));
        assert!(shelf.insert(saved("b", "at 1\n")));
        let old = shelf.encode();
        assert!(!String::from_utf8_lossy(&old).contains("aside"));
        let mut shelf = Shelf::decode(&old).unwrap_or_default();
        assert_eq!(shelf.get("a").map(|s| s.aside.as_str()), Some(""));
        assert!(shelf.remember("a", "at 2\n".to_owned(), "u1"));
        assert!(shelf.remember("b", "at 2\n".to_owned(), "u1"));
        assert!(shelf.set_memory("a", "at 3\nmark 9\n".to_owned(), "u1"));
        assert!(shelf.remember("a", "at 4\n".to_owned(), "u2"));
        assert!(shelf.insert(Saved {
            file: "book-a.txt".to_owned(),
            ..saved("a", "")
        }));
        let back = Shelf::decode(&shelf.encode()).unwrap_or_default();
        assert_eq!(
            back.get("a").map(|s| s.aside.as_str()),
            Some("at 1\nmark 4\n")
        );
        assert_eq!(
            back.get("b").map(|s| s.aside.as_str()),
            Some(""),
            "a place with no marks has nothing to keep"
        );
    }

    #[test]
    fn removing_forgets_the_book_and_a_huge_place_leaves_the_last_kept() {
        let mut shelf = Shelf::default();
        assert!(shelf.insert(saved("a", "at 1\nmark 1\n")));
        assert!(!shelf.remember("a", "x".repeat(MAX_MEMORY + 1), "u1"));
        assert_eq!(
            shelf
                .get("a")
                .map(|saved| (saved.memory.as_str(), saved.owner.as_str())),
            Some(("at 1\nmark 1\n", "")),
            "the memory kept before, and its owner, stay"
        );
        assert!(shelf.remember("a", "at 3\n".to_owned(), "u1"));
        assert_eq!(
            shelf.get("a").map(|saved| saved.memory.as_str()),
            Some("at 3\n")
        );
        shelf.remove("book-a.epub");
        assert_eq!(shelf.get("a"), None);
    }

    #[test]
    fn the_last_book_read_comes_first_and_an_unopened_one_not_at_all() {
        let mut shelf = Shelf::default();
        assert!(shelf.insert(saved("a", "at 2\n")));
        assert!(shelf.insert(saved("b", "at 9\n")));
        assert!(shelf.insert(saved("c", "")));
        let order = |shelf: &Shelf| {
            shelf
                .recent()
                .map(|saved| saved.id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(order(&shelf), ["b", "a"]);
        shelf.remember("a", "at 3\n".to_owned(), "u1");
        assert_eq!(order(&shelf), ["a", "b"]);
        // The order is the record's, so it survives a restart.
        assert_eq!(
            Shelf::decode(&shelf.encode()).as_ref().map(order),
            Some(order(&shelf))
        );
    }

    #[test]
    fn books_are_asked_for_by_id_with_their_details() {
        assert_eq!(
            by_ids_url("https://p", &account(), &["b1", "b 2"]),
            "https://p/Users/u1/Items?Ids=b1,b%202&Fields=Path,People,Overview"
        );
    }
}
