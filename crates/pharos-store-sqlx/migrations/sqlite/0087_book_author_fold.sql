-- V1588 (spec 051 FR-502): a book's author folded for search.
--
-- SQLite's LOWER() folds only ASCII, so a search for an accented author
-- word missed an author stored with a capital accented letter.
-- `book_author_fold` holds Rust's `to_lowercase(book_author)`, written at
-- put() time like `title_fold` (0028); search matches on
-- `COALESCE(book_author_fold, LOWER(book_author))`. Rows from before this
-- migration are filled at startup by the background fold backfill.
ALTER TABLE media_items ADD COLUMN book_author_fold TEXT;
