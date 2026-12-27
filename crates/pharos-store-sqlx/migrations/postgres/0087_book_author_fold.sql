-- V1588 (spec 051 FR-502): a book's author folded for search.
-- Mirror of migrations/sqlite/0087_book_author_fold.sql: both backends
-- search one SQL shape, `COALESCE(book_author_fold, LOWER(book_author))`,
-- with the fold computed in Rust at put() time (full Unicode lowercase,
-- whatever the database's collation). Older rows are filled at startup.
ALTER TABLE media_items ADD COLUMN book_author_fold TEXT;
