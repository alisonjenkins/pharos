//! A book's bookmarks, highlights and notes kept with the account (spec 051
//! FR-905, FR-504; V1589), driven the way the runtime drives them.

use super::*;

const PROSE: &str = "Chapter one.\n\nSome prose to read.\n\nMore prose.\n\nThe end.";

/// What the store was asked to keep under `key`, last.
fn saved_value(commands: &[Command], key: &str) -> Option<String> {
    commands.iter().rev().find_map(|command| match command {
        Command::Store(StoreRequest::Save { key: k, value }) if k == key => {
            Some(String::from_utf8_lossy(value).into_owned())
        }
        _ => None,
    })
}

/// The one POST among `commands` to a URL holding `part`, with its body.
fn posted(commands: &[Command], part: &str) -> Option<(TaskId, String)> {
    spawns(commands)
        .into_iter()
        .find_map(|(id, task)| match task {
            Task::Post { url, body, .. } if url.contains(part) => Some((id, body)),
            _ => None,
        })
}

/// Signed in, on the Books list, with `b1` downloaded and its memory
/// `memory`; then `b1` opened. Returns the commands of the opening.
fn open_with(memory: &str) -> (AppRunner<Pharos>, Vec<Command>) {
    open_as(memory, "u1")
}

/// As [`open_with`], with the marks in `memory` made by account `owner`.
fn open_as(memory: &str, owner: &str) -> (AppRunner<Pharos>, Vec<Command>) {
    let record = books::Shelf {
        saved: vec![books::Saved {
            id: "b1".to_owned(),
            file: "book-b1.txt".to_owned(),
            size: PROSE.len(),
            memory: memory.to_owned(),
            owner: owner.to_owned(),
            aside: String::new(),
        }],
        ..books::Shelf::default()
    }
    .encode();
    let (mut runner, _) = home();
    let commands = runner.action(action_id("section-books"));
    let (list, _) = asked(&commands, "IncludeItemTypes=Book").expect("book list");
    let _ = runner.store_result(StoreResult::Loaded {
        key: books::KEY.to_owned(),
        value: Some(record),
    });
    let _ = runner.task_outcome(
        list,
        ok(r#"{"Items":[{"Id":"b1","Name":"Synthetic Book","Path":"/b/one.txt"}],"TotalRecordCount":1}"#),
    );
    let _ = runner.action(action_id("book-0"));
    let _ = runner.action(action_id("book-read"));
    let commands = runner.store_result(StoreResult::ShelfRead {
        name: "book-b1.txt".to_owned(),
        offset: 0,
        size: u32::try_from(PROSE.len()).expect("small"),
        bytes: PROSE.as_bytes().to_vec(),
    });
    (runner, commands)
}

/// The store keeps the book list record: answers the writes of it still
/// out, one after another. Every command they gave.
fn land_shelf(runner: &mut AppRunner<Pharos>, mut commands: Vec<Command>) -> Vec<Command> {
    let mut all = Vec::new();
    for _ in 0..4 {
        if saved_value(&commands, books::KEY).is_none() {
            break;
        }
        commands = runner.store_result(StoreResult::Saved {
            key: books::KEY.to_owned(),
        });
        all.extend(commands.iter().cloned());
    }
    all
}

/// V1589: opening a book never synced pushes the marks made here and pulls
/// the ones made elsewhere, with `kobo:` locators; the web reader's own
/// annotations are left alone; the record of what both sides hold is kept;
/// and the sync logs its counts.
#[test]
fn opening_a_book_pushes_and_pulls_its_marks() {
    let (mut runner, commands) = open_with("at 0\nmark 1\n");
    let (list, task) = asked(&commands, "/Users/u1/Items/b1/Annotations").expect("the list");
    let Task::Fetch { headers, .. } = task else {
        panic!("the list is a GET");
    };
    assert!(headers.iter().any(|h| h.value.contains("Token=\"t0k\"")));
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: None,
    });
    let commands = runner.task_outcome(
        list,
        ok(r#"{"Items":[
            {"Id":4,"Kind":"Bookmark","Locator":"kobo:b:2"},
            {"Id":5,"Kind":"Highlight","Locator":"epub1:1:0","EndLocator":"epub1:1:9"}
        ],"TotalRecordCount":2}"#),
    );
    let memory = saved_value(&commands, books::KEY).expect("the pulled mark is kept");
    assert!(
        memory.contains("mark 1") && memory.contains("mark 2"),
        "{memory}"
    );
    let (push, body) = posted(&commands, "/Users/u1/Items/b1/Annotations").expect("a push");
    assert_eq!(body, r#"{"Kind":"Bookmark","Locator":"kobo:b:1"}"#);
    let pulled = commands;
    let commands = runner.task_outcome(push, ok(r#"{"Id":9,"Kind":"Bookmark"}"#));
    assert!(
        saved_value(&commands, "ann-b1").is_none(),
        "the record waits for the shelf write holding the pulled mark"
    );
    let ended = commands;
    let commands = land_shelf(&mut runner, pulled);
    let record = saved_value(&commands, "ann-b1").expect("the record");
    assert_eq!(record.lines().next(), Some("v1 u1"));
    assert!(
        record.contains("b:1 ") && record.contains("b:2 "),
        "{record}"
    );
    assert!(logged(
        &commands,
        "pharos: annotation sync record book=b1 outcome=kept reason=shelf write"
    ));
    assert!(logged(
        &ended,
        "pharos: annotation sync book=b1 trigger=open outcome=synced pushed=1 pulled=1 \
         removed=0 removed_here=0 removed_there=0 refused=0 failed=0 foreign=1"
    ));
}

/// V1589: a mark in the record and gone from one side was deleted there:
/// deleted on pharos when gone here, taken away here when gone there, never
/// copied back; and leaving the book syncs.
#[test]
fn leaving_a_book_carries_deletions_both_ways() {
    let (mut runner, commands) = open_with("at 0\nmark 2\nmark 3\nmark 7\n");
    let (list, _) = asked(&commands, "/Annotations").expect("the list");
    let mut before = sync::Record::new("u1");
    for key in ["b:2", "b:3", "b:5"] {
        before.keys.insert(key.to_owned(), sync::fingerprint(""));
    }
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: Some(before.encode()),
    });
    let commands = runner.task_outcome(
        list,
        ok(r#"{"Items":[
            {"Id":8,"Kind":"Bookmark","Locator":"kobo:b:2"},
            {"Id":9,"Kind":"Bookmark","Locator":"kobo:b:5"}
        ],"TotalRecordCount":2}"#),
    );
    let shelf_write = commands.clone();
    let memory = saved_value(&commands, books::KEY).expect("mark 3 taken away");
    assert!(
        !memory.contains("mark 3") && memory.contains("mark 7"),
        "{memory}"
    );
    let (delete, body) = posted(&commands, "/Annotations/9/Delete").expect("a delete");
    assert_eq!(body, "");
    let commands = runner.task_outcome(delete, TaskOutcome::Completed(Vec::new()));
    let (push, body) = posted(&commands, "/Annotations").expect("a push");
    assert!(body.contains("kobo:b:7"), "{body}");
    // Pharos refuses it (a 4xx reaches the app as not found).
    let commands = runner.task_outcome(push, TaskOutcome::Failed(TaskError::NotFound));
    let ended = commands;
    let commands = land_shelf(&mut runner, shelf_write);
    let record = saved_value(&commands, "ann-b1").expect("the record");
    assert!(record.contains("b:2 ") && !record.contains("b:3 ") && !record.contains("b:5 "));
    assert!(
        !record.contains("b:7 "),
        "a refused push is sent again next time: {record}"
    );
    assert!(logged(
        &ended,
        "outcome=partial pushed=0 pulled=0 removed=2 removed_here=1 removed_there=1 refused=1"
    ));
    assert!(logged(&ended, "reason=pharos refused mark b:7"));

    // Leaving the book syncs again.
    let commands = runner.action(ActionId::BACK);
    assert!(asked(&commands, "/Users/u1/Items/b1/Annotations").is_some());
}

/// Delete `b:5` (id 9) on pharos for a reader whose record holds it and
/// whose memory does not; pharos answers not found. Every command since.
fn delete_answered_not_found(runner: &mut AppRunner<Pharos>, opened: &[Command]) -> Vec<Command> {
    let (list, _) = asked(opened, "/Annotations").expect("the list");
    let mut before = sync::Record::new("u1");
    before.keys.insert("b:5".to_owned(), sync::fingerprint(""));
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: Some(before.encode()),
    });
    let commands = runner.task_outcome(
        list,
        ok(r#"{"Items":[{"Id":9,"Kind":"Bookmark","Locator":"kobo:b:5"}],"TotalRecordCount":1}"#),
    );
    let (delete, _) = posted(&commands, "/Annotations/9/Delete").expect("a delete");
    let mut all = commands;
    all.extend(runner.task_outcome(delete, TaskOutcome::Failed(TaskError::NotFound)));
    all
}

/// Answers, in the order asked, every store request among `commands` and
/// those the answers give: a save kept, a forget done, a load of the sync
/// record with `record`. Every command they gave, `commands` first.
fn settle(
    runner: &mut AppRunner<Pharos>,
    commands: Vec<Command>,
    record: Option<&str>,
) -> Vec<Command> {
    let mut all = commands;
    let mut next = 0;
    for _ in 0..32 {
        let Some(request) = all[next..]
            .iter()
            .position(|c| matches!(c, Command::Store(_)))
        else {
            break;
        };
        next += request;
        let Command::Store(request) = all[next].clone() else {
            break;
        };
        next += 1;
        let answer = match request {
            StoreRequest::Save { key, .. } => StoreResult::Saved { key },
            StoreRequest::Forget { key } => StoreResult::Forgotten { key },
            StoreRequest::Load { key } => StoreResult::Loaded {
                key,
                value: record.map(|r| r.as_bytes().to_vec()),
            },
            _ => continue,
        };
        let more = runner.store_result(answer);
        all.extend(more);
    }
    all
}

/// V1589: a delete pharos answers not found (the annotation gone already,
/// or the item hidden from this account: the two look the same) keeps the
/// key in the record, so the delete is sent again when the mark is listed
/// again, never pulled back as new.
#[test]
fn a_delete_answered_not_found_is_sent_again_when_the_mark_is_listed() {
    let (mut runner, opened) = open_with("at 0\n");
    let commands = delete_answered_not_found(&mut runner, &opened);
    assert!(logged(
        &commands,
        "outcome=partial pushed=0 pulled=0 removed=0 removed_here=0 removed_there=0 \
         refused=0 failed=1"
    ));
    assert!(logged(
        &commands,
        "reason=delete of annotation 9 (mark b:5) answered not found: kept for the next \
         list to confirm"
    ));
    let all = settle(&mut runner, commands, None);
    let record = saved_value(&all, "ann-b1").expect("the record");
    assert!(record.contains("b:5 "), "the key is kept: {record}");

    // The item is seen again: the mark is listed, and is deleted again.
    let commands = runner.action(ActionId::BACK);
    let (list, _) = asked(&commands, "/Annotations").expect("the leave sync");
    let all = settle(&mut runner, commands, Some(&record));
    let commands = runner.task_outcome(
        list,
        ok(r#"{"Items":[{"Id":9,"Kind":"Bookmark","Locator":"kobo:b:5"}],"TotalRecordCount":1}"#),
    );
    assert!(posted(&commands, "/Annotations/9/Delete").is_some());
    assert!(
        saved_value(&all, books::KEY)
            .into_iter()
            .chain(saved_value(&commands, books::KEY))
            .all(|m| !m.contains("mark 5")),
        "never pulled back"
    );
}

/// V1589: once a list confirms the mark not found is gone, the record no
/// longer holds its key.
#[test]
fn a_delete_answered_not_found_is_forgotten_once_a_list_lacks_the_mark() {
    let (mut runner, opened) = open_with("at 0\n");
    let commands = delete_answered_not_found(&mut runner, &opened);
    let all = settle(&mut runner, commands, None);
    let record = saved_value(&all, "ann-b1").expect("the record");
    let commands = runner.action(ActionId::BACK);
    let (list, _) = asked(&commands, "/Annotations").expect("the leave sync");
    let _ = settle(&mut runner, commands, Some(&record));
    let commands = runner.task_outcome(list, ok(r#"{"Items":[],"TotalRecordCount":0}"#));
    assert!(posted(&commands, "/Delete").is_none());
    let all = settle(&mut runner, commands, None);
    let record = saved_value(&all, "ann-b1").expect("the record");
    assert!(!record.contains("b:5 "), "{record}");
}

/// Offline, nothing changes on either side, the record is left as it was,
/// and the line says so.
#[test]
fn an_offline_sync_changes_nothing() {
    let (mut runner, commands) = open_with("at 0\nmark 1\n");
    let (list, _) = asked(&commands, "/Annotations").expect("the list");
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: None,
    });
    let commands = runner.task_outcome(list, TaskOutcome::Failed(TaskError::Offline));
    assert!(saved_value(&commands, "ann-b1").is_none());
    assert!(spawns(&commands).is_empty());
    assert!(logged(
        &commands,
        "trigger=open outcome=offline pushed=0 pulled=0"
    ));
}

/// A record written for another account is none: nothing on this account's
/// pharos is taken as deleted here.
#[test]
fn another_accounts_record_deletes_nothing() {
    let (mut runner, commands) = open_with("at 0\nmark 1\n");
    let (list, _) = asked(&commands, "/Annotations").expect("the list");
    let mut theirs = sync::Record::new("someone-else");
    theirs.keys.insert("b:1".to_owned(), sync::fingerprint(""));
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: Some(theirs.encode()),
    });
    let commands = runner.task_outcome(list, ok(r#"{"Items":[],"TotalRecordCount":0}"#));
    let (_, body) = posted(&commands, "/Annotations").expect("pushed, not deleted here");
    assert!(body.contains("kobo:b:1"));
}

/// V1589: a record that says a pulled mark is here waits for the shelf
/// write that holds it, and is dropped when that write fails, so a later
/// sync never takes the mark as deleted here and deletes it on pharos.
#[test]
fn a_failed_shelf_write_keeps_no_record_of_the_pull() {
    let (mut runner, commands) = open_with("at 0\n");
    let (list, _) = asked(&commands, "/Annotations").expect("the list");
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: None,
    });
    let commands = runner.task_outcome(
        list,
        ok(r#"{"Items":[{"Id":4,"Kind":"Bookmark","Locator":"kobo:b:2"}],"TotalRecordCount":1}"#),
    );
    assert!(saved_value(&commands, books::KEY).is_some_and(|m| m.contains("mark 2")));
    assert!(logged(
        &commands,
        "trigger=open outcome=synced pushed=0 pulled=1"
    ));
    assert!(
        saved_value(&commands, "ann-b1").is_none(),
        "not before the shelf holds the mark"
    );
    let commands = runner.store_result(StoreResult::Denied(kobo_sdk::StoreError::TooFull));
    assert!(saved_value(&commands, "ann-b1").is_none());
    assert!(logged(
        &commands,
        "pharos: annotation sync record book=b1 outcome=dropped reason=shelf write"
    ));
}

/// V1589: after a failed shelf write, the shelf in memory holds a pulled
/// mark that no write kept. A later sync sees the mark as agreed only
/// because of that memory; its record waits for a write of the shelf to
/// land, and is dropped when that fails too, so a reader started again
/// with the shelf as it was kept never takes the mark as deleted here and
/// deletes pharos's only copy.
#[test]
fn a_record_after_a_failed_shelf_write_waits_for_one_that_lands() {
    let (mut runner, commands) = open_with("at 0\n");
    let (list, _) = asked(&commands, "/Annotations").expect("the list");
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: None,
    });
    let listed =
        r#"{"Items":[{"Id":4,"Kind":"Bookmark","Locator":"kobo:b:2"}],"TotalRecordCount":1}"#;
    let commands = runner.task_outcome(list, ok(listed));
    assert!(saved_value(&commands, books::KEY).is_some_and(|m| m.contains("mark 2")));
    let mut all = runner.store_result(StoreResult::Denied(kobo_sdk::StoreError::TooFull));
    // Leaving writes the shelf again and syncs; that write fails too.
    let commands = runner.action(ActionId::BACK);
    let (list, _) = asked(&commands, "/Annotations").expect("the leave sync");
    all.extend(commands);
    all.extend(runner.store_result(StoreResult::Denied(kobo_sdk::StoreError::TooFull)));
    all.extend(runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: None,
    }));
    let commands = runner.task_outcome(list, ok(listed));
    assert!(logged(&commands, "trigger=leave outcome=synced"));
    assert!(
        saved_value(&commands, "ann-b1").is_none(),
        "not before a shelf write holding mark 2 lands"
    );
    assert!(
        saved_value(&commands, books::KEY).is_some_and(|m| m.contains("mark 2")),
        "the shelf is written again for the record"
    );
    all.extend(commands);
    let commands = runner.store_result(StoreResult::Denied(kobo_sdk::StoreError::TooFull));
    assert!(logged(
        &commands,
        "pharos: annotation sync record book=b1 outcome=dropped reason=shelf write 3 \
         holding its marks failed"
    ));
    all.extend(commands);
    let record = saved_value(&all, "ann-b1");
    assert!(record.is_none(), "{record:?}");
}

/// V1589: once the shelf write a record waits on lands after an earlier
/// one failed, the record is kept.
#[test]
fn a_record_after_a_failed_shelf_write_is_kept_once_one_lands() {
    let (mut runner, commands) = open_with("at 0\n");
    let (list, _) = asked(&commands, "/Annotations").expect("the list");
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: None,
    });
    let listed =
        r#"{"Items":[{"Id":4,"Kind":"Bookmark","Locator":"kobo:b:2"}],"TotalRecordCount":1}"#;
    let _ = runner.task_outcome(list, ok(listed));
    let _ = runner.store_result(StoreResult::Denied(kobo_sdk::StoreError::TooFull));
    let commands = runner.action(ActionId::BACK);
    let (list, _) = asked(&commands, "/Annotations").expect("the leave sync");
    // This time the shelf write lands before the leave sync ends.
    let _ = runner.store_result(StoreResult::Saved {
        key: books::KEY.to_owned(),
    });
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: None,
    });
    let commands = runner.task_outcome(list, ok(listed));
    let record = saved_value(&commands, "ann-b1").expect("kept at once: the shelf is written");
    assert!(record.contains("b:2 "), "{record}");
}

/// V1589: marks another account made on this reader are neither shown to
/// this one nor pushed into its pharos, and that account's record is
/// forgotten, so nothing of this account's is taken as deleted.
#[test]
fn another_accounts_marks_are_neither_shown_nor_synced() {
    let (mut runner, commands) = open_as("at 0\nmark 1\n", "someone-else");
    assert!(logged(
        &commands,
        "pharos: annotation marks book=b1 outcome=left reason=another account's marks=1"
    ));
    let (list, _) = asked(&commands, "/Annotations").expect("the list");
    // The store answers in turn: the handoff write first, then the load.
    let written = runner.store_result(StoreResult::Saved {
        key: books::KEY.to_owned(),
    });
    assert!(forgets_record(&written));
    // Even a record of this account's, read back before the forget landed,
    // is not this memory's.
    let mut stale = sync::Record::new("u1");
    stale.keys.insert("b:5".to_owned(), sync::fingerprint(""));
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: Some(stale.encode()),
    });
    let commands = runner.task_outcome(
        list,
        ok(r#"{"Items":[
            {"Id":4,"Kind":"Bookmark","Locator":"kobo:b:2"},
            {"Id":5,"Kind":"Bookmark","Locator":"kobo:b:5"}
        ],"TotalRecordCount":2}"#),
    );
    assert!(
        posted(&commands, "/Annotations").is_none(),
        "nothing pushed or deleted"
    );
    let shelf = saved_value(&commands, books::KEY).expect("this account's marks kept");
    let decoded = books::Shelf::decode(shelf.as_bytes()).unwrap_or_default();
    let saved = decoded.get("b1").cloned().expect("b1");
    assert_eq!(saved.owner, "u1");
    assert!(
        saved.memory.contains("mark 2")
            && saved.memory.contains("mark 5")
            && !saved.memory.contains("mark 1"),
        "{}",
        saved.memory
    );
}

/// V1589: marks kept by a download from before marks named their account
/// have no owner on record. On a shared reader they may be anyone's, so the
/// account opening the book neither sees them nor pushes them into its
/// own: it opens without them, and their record is forgotten.
#[test]
fn marks_of_an_unknown_owner_are_neither_shown_nor_synced() {
    let (mut runner, commands) = open_as("at 0\nmark 1\n", "");
    assert!(logged(
        &commands,
        "pharos: annotation marks book=b1 outcome=kept_aside reason=no owner on record marks=1"
    ));
    assert!(commands.iter().any(|command| matches!(
        command,
        Command::Store(StoreRequest::Forget { key }) if key == "ann-b1"
    )));
    let (list, _) = asked(&commands, "/Annotations").expect("the list");
    let _ = settle(&mut runner, commands, None);
    let commands = runner.task_outcome(list, ok(r#"{"Items":[],"TotalRecordCount":0}"#));
    assert!(
        posted(&commands, "/Annotations").is_none(),
        "mark 1 is not pushed"
    );
    let _ = settle(&mut runner, commands, None);
    // Leaving keeps the place as this account's, without mark 1.
    let commands = runner.action(ActionId::BACK);
    let shelf = saved_value(&commands, books::KEY).expect("the shelf kept");
    let decoded = books::Shelf::decode(shelf.as_bytes()).unwrap_or_default();
    let saved = decoded.get("b1").cloned().expect("b1");
    assert_eq!(saved.owner, "u1");
    assert!(!saved.memory.contains("mark 1"), "{}", saved.memory);
    assert_eq!(saved.aside, "at 0\nmark 1\n", "the marks are kept, aside");
}

/// The record of a shelf holding `books`: id, memory and owner of each.
fn shelf_of(books: &[(&str, &str, &str)]) -> Vec<u8> {
    books::Shelf {
        saved: books
            .iter()
            .map(|(id, memory, owner)| books::Saved {
                id: (*id).to_owned(),
                file: format!("book-{id}.txt"),
                size: PROSE.len(),
                memory: (*memory).to_owned(),
                owner: (*owner).to_owned(),
                aside: String::new(),
            })
            .collect(),
        ..books::Shelf::default()
    }
    .encode()
}

/// Opens the `index`th book of the list, `b<index + 1>`, off the shelf.
fn read_book(runner: &mut AppRunner<Pharos>, index: usize) -> Vec<Command> {
    let mut all = runner.action(action_id(&format!("book-{index}")));
    all.extend(runner.action(action_id("book-read")));
    all.extend(runner.store_result(StoreResult::ShelfRead {
        name: format!("book-b{}.txt", index + 1),
        offset: 0,
        size: u32::try_from(PROSE.len()).expect("small"),
        bytes: PROSE.as_bytes().to_vec(),
    }));
    all
}

/// V1589: a sync waiting for another is kept per book. Leaving a book with a
/// new bookmark while its open sync runs, then opening a second book, still
/// sends the bookmark; a second ask for one book replaces its first.
#[test]
fn a_waiting_sync_is_not_lost_to_another_books() {
    let record = shelf_of(&[("b1", "at 0\nmark 7\n", "u1"), ("b2", "at 0\n", "u1")]);
    let (mut runner, _) = home();
    let commands = runner.action(action_id("section-books"));
    let (list, _) = asked(&commands, "IncludeItemTypes=Book").expect("book list");
    let _ = runner.store_result(StoreResult::Loaded {
        key: books::KEY.to_owned(),
        value: Some(record),
    });
    let _ = runner.task_outcome(
        list,
        ok(r#"{"Items":[{"Id":"b1","Name":"One","Path":"/b/one.txt"},
            {"Id":"b2","Name":"Two","Path":"/b/two.txt"}],"TotalRecordCount":2}"#),
    );
    let commands = read_book(&mut runner, 0);
    let (list, _) = asked(&commands, "/Items/b1/Annotations").expect("the open sync");
    let _ = settle(&mut runner, commands, None);
    let commands = runner.task_outcome(list, ok(r#"{"Items":[],"TotalRecordCount":0}"#));
    let (push, _) = posted(&commands, "/Items/b1/Annotations").expect("mark 7 pushed");

    // A new bookmark, after the open sync planned; then leave, and open b2.
    let commands = runner.action(action_id("reader-bookmark"));
    let _ = settle(&mut runner, commands, None);
    let commands = runner.action(ActionId::BACK);
    assert!(logged(
        &commands,
        "pharos: annotation sync queued book=b1 trigger=leave reason=a sync of book b1 is running"
    ));
    let _ = settle(&mut runner, commands, None);
    let commands = read_book(&mut runner, 1);
    assert!(logged(
        &commands,
        "annotation sync queued book=b2 trigger=open"
    ));
    let _ = settle(&mut runner, commands, None);
    // b2 is left too: its two asks are one sync.
    let commands = runner.action(ActionId::BACK);
    let _ = settle(&mut runner, commands, None);

    let commands = runner.task_outcome(push, ok(r#"{"Id":9}"#));
    let (list, _) = asked(&commands, "/Items/b1/Annotations").expect("b1's leave sync");
    let _ = settle(&mut runner, commands, None);
    let commands = runner.task_outcome(
        list,
        ok(r#"{"Items":[{"Id":9,"Kind":"Bookmark","Locator":"kobo:b:7"}],"TotalRecordCount":1}"#),
    );
    let (push, body) = posted(&commands, "/Items/b1/Annotations").expect("the new bookmark");
    assert!(body.contains("kobo:b:0"), "{body}");
    let _ = settle(&mut runner, commands, None);
    let commands = runner.task_outcome(push, ok(r#"{"Id":10}"#));
    let (list, _) = asked(&commands, "/Items/b2/Annotations").expect("b2's sync");
    let _ = settle(&mut runner, commands, None);
    let commands = runner.task_outcome(list, ok(r#"{"Items":[],"TotalRecordCount":0}"#));
    assert!(logged(&commands, "book=b2 trigger=leave outcome=synced"));
    assert!(
        asked(&commands, "/Annotations").is_none(),
        "one sync of b2, not two"
    );
}

/// V1589: a book another account made marks in, opened here and failing to
/// open, keeps that account's marks on the shelf and its sync record.
#[test]
fn a_failed_open_keeps_the_other_accounts_marks_and_record() {
    let record = books::Shelf {
        saved: vec![books::Saved {
            id: "b1".to_owned(),
            file: "book-b1.epub".to_owned(),
            size: 8,
            memory: "at 0\nmark 1\n".to_owned(),
            owner: "someone-else".to_owned(),
            aside: String::new(),
        }],
        ..books::Shelf::default()
    }
    .encode();
    let (mut runner, _) = home();
    let commands = runner.action(action_id("section-books"));
    let (list, _) = asked(&commands, "IncludeItemTypes=Book").expect("book list");
    let _ = runner.store_result(StoreResult::Loaded {
        key: books::KEY.to_owned(),
        value: Some(record),
    });
    let _ = runner.task_outcome(
        list,
        ok(r#"{"Items":[{"Id":"b1","Name":"One","Path":"/b/one.epub"}],"TotalRecordCount":1}"#),
    );
    let mut all = runner.action(action_id("book-0"));
    all.extend(runner.action(action_id("book-read")));
    let junk = b"PK\x03\x04junk";
    let mut next = 0;
    while next < all.len() {
        let more = match all[next].clone() {
            Command::Store(StoreRequest::ShelfRead {
                name,
                offset,
                length,
            }) => {
                let at = (offset as usize).min(junk.len());
                let until = junk.len().min(at + length as usize);
                runner.store_result(StoreResult::ShelfRead {
                    name,
                    offset,
                    size: 8,
                    bytes: junk[at..until].to_vec(),
                })
            }
            Command::Store(StoreRequest::Save { key, .. }) => {
                runner.store_result(StoreResult::Saved { key })
            }
            _ => Vec::new(),
        };
        all.extend(more);
        next += 1;
    }
    assert!(
        logged(&all, "pharos: book open refused id=b1 from=shelf why="),
        "{all:?}"
    );
    assert!(
        saved_value(&all, books::KEY).is_none(),
        "the shelf is theirs"
    );
    assert!(!forgets_record(&all), "their record stays");
    assert!(logged(
        &all,
        "pharos: annotation sync record book=b1 outcome=kept reason=the book did not open, \
         so the shelf stays the other account's: "
    ));
}

/// Removing a download stops its sync, and the sync asked for after it,
/// so no record is written for a book no longer here.
#[test]
fn removing_a_download_stops_its_sync() {
    let (mut runner, commands) = open_with("at 0\nmark 1\n");
    let (list, _) = asked(&commands, "/Annotations").expect("the list");
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: None,
    });
    let commands = runner.task_outcome(list, ok(r#"{"Items":[],"TotalRecordCount":0}"#));
    let (push, _) = posted(&commands, "/Annotations").expect("a push");
    // Leaving asks for another sync, queued behind this one.
    let commands = runner.action(ActionId::BACK);
    assert!(asked(&commands, "/Annotations").is_none());
    let _ = runner.action(action_id("book-menu-0"));
    let commands = runner.action(action_id("book-remove"));
    assert!(commands
        .iter()
        .any(|command| matches!(command, Command::Cancel(id) if *id == push)));
    assert!(logged(
        &commands,
        "trigger=open outcome=skipped pushed=0 pulled=0"
    ));
    assert!(logged(&commands, "reason=the download was removed"));
    let commands = runner.task_outcome(push, ok(r#"{"Id":9}"#));
    assert!(saved_value(&commands, "ann-b1").is_none());
    assert!(
        asked(&commands, "/Annotations").is_none(),
        "the queued sync is gone"
    );
}

/// A list longer than a page is read a page at a time, each bounded under
/// the runtime's fetch cap, and planned once it is whole; one that changes
/// while it is read is not planned at all.
#[test]
fn a_long_list_is_read_a_page_at_a_time() {
    let (mut runner, commands) = open_with("at 0\n");
    let (list, task) = asked(&commands, "/Annotations").expect("the list");
    assert!(url_of(&task).is_some_and(|url| url.ends_with("?StartIndex=0&Limit=50")));
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: None,
    });
    let commands = runner.task_outcome(
        list,
        ok(r#"{"Items":[{"Id":4,"Kind":"Bookmark","Locator":"kobo:b:2"}],"TotalRecordCount":2}"#),
    );
    assert!(
        saved_value(&commands, books::KEY).is_none(),
        "not planned yet"
    );
    let (next, task) = asked(&commands, "/Annotations").expect("the next page");
    assert!(url_of(&task).is_some_and(|url| url.ends_with("?StartIndex=1&Limit=50")));
    let commands = runner.task_outcome(
        next,
        ok(r#"{"Items":[{"Id":6,"Kind":"Bookmark","Locator":"kobo:b:3"}],"TotalRecordCount":2}"#),
    );
    let memory = saved_value(&commands, books::KEY).expect("both pulled");
    assert!(
        memory.contains("mark 2") && memory.contains("mark 3"),
        "{memory}"
    );
    assert!(logged(&commands, "outcome=synced pushed=0 pulled=2"));
}

/// A list whose count changes between pages is not planned on: a page
/// boundary that moved could hide a mark, which would then be taken as
/// deleted.
#[test]
fn a_list_that_changes_while_it_is_read_changes_nothing() {
    let (mut runner, commands) = open_with(
        "at 0
mark 1
",
    );
    let (list, _) = asked(&commands, "/Annotations").expect("the list");
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: None,
    });
    let commands = runner.task_outcome(
        list,
        ok(r#"{"Items":[{"Id":4,"Kind":"Bookmark","Locator":"kobo:b:2"}],"TotalRecordCount":2}"#),
    );
    let (next, _) = asked(&commands, "/Annotations").expect("the next page");
    let commands = runner.task_outcome(
        next,
        ok(r#"{"Items":[{"Id":6,"Kind":"Bookmark","Locator":"kobo:b:3"}],"TotalRecordCount":3}"#),
    );
    assert!(spawns(&commands).is_empty() && saved_value(&commands, "ann-b1").is_none());
    assert!(logged(
        &commands,
        "outcome=failed pushed=0 pulled=0 removed=0 removed_here=0 removed_there=0 refused=0 \
         failed=0 foreign=0 conflicts=0 kept_apart=0 reason=the list changed while it was read: 2 then 3"
    ));
}

/// A list that changes between pages with its count the same (a mark
/// deleted and another added) moves a mark past the page boundary unseen;
/// pharos's revision says so, and nothing is planned: nothing deleted on
/// either side, no record kept.
#[test]
fn a_list_whose_revision_changes_between_pages_changes_nothing() {
    let (mut runner, commands) = open_with("at 0\nmark 2\nmark 3\n");
    let (list, _) = asked(&commands, "/Annotations").expect("the list");
    let mut before = sync::Record::new("u1");
    for key in ["b:2", "b:3"] {
        before.keys.insert(key.to_owned(), sync::fingerprint(""));
    }
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: Some(before.encode()),
    });
    // Pharos holds 4 (b:2) and 6 (b:3).
    let commands = runner.task_outcome(
        list,
        ok(
            r#"{"Items":[{"Id":4,"Kind":"Bookmark","Locator":"kobo:b:2"}],
            "TotalRecordCount":2,"Revision":"r1"}"#,
        ),
    );
    let (next, _) = asked(&commands, "/Annotations").expect("the next page");
    // Meanwhile 4 goes and 7 (b:9) comes: the second page of the new list
    // starts past 6, which neither page shows.
    let commands = runner.task_outcome(
        next,
        ok(
            r#"{"Items":[{"Id":7,"Kind":"Bookmark","Locator":"kobo:b:9"}],
            "TotalRecordCount":2,"Revision":"r2"}"#,
        ),
    );
    assert!(
        posted(&commands, "/Delete").is_none(),
        "nothing deleted there"
    );
    assert!(spawns(&commands).is_empty());
    assert!(
        saved_value(&commands, books::KEY).is_none(),
        "nothing taken away here"
    );
    assert!(saved_value(&commands, "ann-b1").is_none());
    assert!(logged(
        &commands,
        "outcome=failed pushed=0 pulled=0 removed=0 removed_here=0 removed_there=0 refused=0 \
         failed=0 foreign=0 conflicts=0 kept_apart=0 reason=the list changed while it was read: \
         revision r1 then r2"
    ));
}

/// A server that stops sending the revision part-way is read as a list
/// that changed.
#[test]
fn a_revision_missing_from_a_later_page_changes_nothing() {
    let (mut runner, commands) = open_with("at 0\nmark 2\n");
    let (list, _) = asked(&commands, "/Annotations").expect("the list");
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: None,
    });
    let commands = runner.task_outcome(
        list,
        ok(
            r#"{"Items":[{"Id":4,"Kind":"Bookmark","Locator":"kobo:b:2"}],
            "TotalRecordCount":2,"Revision":"r1"}"#,
        ),
    );
    let (next, _) = asked(&commands, "/Annotations").expect("the next page");
    let commands = runner.task_outcome(
        next,
        ok(r#"{"Items":[{"Id":6,"Kind":"Bookmark","Locator":"kobo:b:3"}],"TotalRecordCount":2}"#),
    );
    assert!(spawns(&commands).is_empty() && saved_value(&commands, "ann-b1").is_none());
    assert!(logged(
        &commands,
        "reason=the list changed while it was read: revision r1 then none"
    ));
}

/// Opens `b1` with no marks and keeps a new type size (shelf write 1, left
/// out), pulls `mark 2` from pharos (it waits for write 2, sent once write 1
/// lands), closes the book, lands write 1, and runs the leave sync to its
/// end with write 2 still out. Every command since the pull.
fn leave_while_the_pull_is_unwritten(
    runner: &mut AppRunner<Pharos>,
    opened: &[Command],
) -> Vec<Command> {
    let (list, _) = asked(opened, "/Annotations").expect("the list");
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: None,
    });
    let commands = runner.action(action_id("reader-larger"));
    assert!(saved_value(&commands, books::KEY).is_some(), "write 1");
    let mut all = runner.task_outcome(
        list,
        ok(r#"{"Items":[{"Id":4,"Kind":"Bookmark","Locator":"kobo:b:2"}],"TotalRecordCount":1}"#),
    );
    assert!(logged(
        &all,
        "trigger=open outcome=synced pushed=0 pulled=1"
    ));
    let commands = runner.action(ActionId::BACK);
    let (list, _) = asked(&commands, "/Users/u1/Items/b1/Annotations").expect("the leave sync");
    all.extend(commands);
    // The store answers in turn: write 1 first, then the leave sync's
    // record load; write 2, holding mark 2, goes out between them.
    let commands = runner.store_result(StoreResult::Saved {
        key: books::KEY.to_owned(),
    });
    assert!(
        saved_value(&commands, books::KEY).is_some_and(|m| m.contains("mark 2")),
        "write 2"
    );
    all.extend(commands);
    all.extend(runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: None,
    }));
    all.extend(runner.task_outcome(
        list,
        ok(r#"{"Items":[{"Id":4,"Kind":"Bookmark","Locator":"kobo:b:2"}],"TotalRecordCount":1}"#),
    ));
    assert!(logged(&all, "trigger=leave outcome=synced"));
    all
}

/// V1589: a leave sync that ends while the shelf write holding marks the
/// open sync pulled is still out sees them as agreed only because they are
/// in the memory: its record waits for that write too, and is dropped when
/// it fails, so a later sync on a reader whose shelf lacks the mark never
/// deletes it on pharos.
#[test]
fn closing_before_the_pull_is_written_keeps_no_record_when_it_fails() {
    let (mut runner, opened) = open_with("at 0\n");
    let mut all = leave_while_the_pull_is_unwritten(&mut runner, &opened);
    assert!(
        saved_value(&all, "ann-b1").is_none(),
        "not before the shelf holds the pulled mark"
    );
    let commands = runner.store_result(StoreResult::Denied(kobo_sdk::StoreError::TooFull));
    assert!(logged(
        &commands,
        "pharos: annotation sync record book=b1 outcome=dropped reason=shelf write 2 \
         holding its marks failed"
    ));
    all.extend(commands);
    let record = saved_value(&all, "ann-b1");
    assert!(record.is_none(), "{record:?}");

    // The reader starts again with the shelf as it was written: no mark 2.
    let (mut runner, commands) = open_with("at 0\n");
    let (list, _) = asked(&commands, "/Annotations").expect("the list");
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: record.map(String::into_bytes),
    });
    let commands = runner.task_outcome(
        list,
        ok(r#"{"Items":[{"Id":4,"Kind":"Bookmark","Locator":"kobo:b:2"}],"TotalRecordCount":1}"#),
    );
    assert!(
        posted(&commands, "/Delete").is_none(),
        "mark 2 kept on pharos"
    );
    assert!(saved_value(&commands, books::KEY).is_some_and(|m| m.contains("mark 2")));
}

/// V1589: when the shelf write the leave sync's record waits on lands, the
/// record is kept, and says the pulled mark is here.
#[test]
fn closing_before_the_pull_is_written_keeps_the_record_once_it_lands() {
    let (mut runner, opened) = open_with("at 0\n");
    let all = leave_while_the_pull_is_unwritten(&mut runner, &opened);
    assert!(saved_value(&all, "ann-b1").is_none());
    let commands = land_shelf(&mut runner, all);
    let record = saved_value(&commands, "ann-b1").expect("the record");
    assert!(record.contains("b:2 "), "{record}");
    assert!(logged(
        &commands,
        "pharos: annotation sync record book=b1 outcome=kept reason=shelf write 2 \
         holding its marks landed"
    ));
}

/// `memory` with three long notes added, so that its encoding, as the
/// reader writes it, is 3 or 4 bytes short of what the shelf keeps: a
/// bookmark more passes it.
fn near_cap(memory: &str) -> String {
    let with = |last: usize| {
        let note = |n: usize| "61".repeat(n);
        let text = format!(
            "{memory}ann 1 1 0 1 4 {}\nann 2 2 0 2 4 {}\nann 3 3 0 3 4 {}\n",
            note(3000),
            note(3000),
            note(last)
        );
        String::from_utf8(kobo_read::Memory::decode(text.as_bytes()).encode()).expect("text")
    };
    let mut last = 1;
    while last < 4000 && with(last + 1).len() <= books::MAX_MEMORY - 3 {
        last += 1;
    }
    let memory = with(last);
    assert!((books::MAX_MEMORY - 4..=books::MAX_MEMORY - 3).contains(&memory.len()));
    memory
}

/// V1589: a memory grown past what the shelf keeps is refused, never kept
/// empty: the marks kept before stay on the shelf, the line names the size
/// and the cap, and the leave sync compares nothing with it, so no mark
/// is deleted on pharos.
#[test]
fn a_memory_past_the_cap_keeps_the_last_marks_and_deletes_nothing() {
    let memory = near_cap("at 0\n");
    let (mut runner, commands) = open_with(&memory);
    let (list, _) = asked(&commands, "/Annotations").expect("the list");
    let mut before = sync::Record::new("u1");
    before
        .keys
        .insert("r:1.0-1.4".to_owned(), sync::fingerprint(""));
    let record = String::from_utf8(before.encode()).expect("text");
    let mut all = settle(&mut runner, commands, Some(&record));
    all.extend(runner.task_outcome(list, TaskOutcome::Failed(TaskError::Offline)));

    // A bookmark more passes the cap.
    let commands = runner.action(action_id("reader-bookmark"));
    let bytes = memory.len() + "mark 0\n".len();
    assert!(logged(
        &commands,
        &format!(
            "pharos: book memory book=b1 outcome=refused bytes={bytes} cap={}",
            books::MAX_MEMORY
        )
    ));
    // Any shelf write is answered, in turn, so the store keeps it.
    all.extend(settle(&mut runner, commands, None));
    let commands = runner.action(ActionId::BACK);
    let (list, _) = asked(&commands, "/Users/u1/Items/b1/Annotations").expect("the leave sync");
    all.extend(settle(&mut runner, commands, Some(&record)));
    let commands = runner.task_outcome(
        list,
        ok(
            r#"{"Items":[{"Id":8,"Kind":"Highlight","Locator":"kobo:r:1.0",
            "EndLocator":"kobo:r:1.4"}],"TotalRecordCount":1}"#,
        ),
    );
    assert!(
        posted(&commands, "/Delete").is_none(),
        "the highlight kept on pharos"
    );
    assert!(logged(
        &commands,
        &format!(
            "trigger=leave outcome=skipped pushed=0 pulled=0 removed=0 removed_here=0 \
             removed_there=0 refused=0 failed=0 foreign=0 conflicts=0 kept_apart=0 reason=the book's memory of \
             {bytes} bytes passed {} and was not kept",
            books::MAX_MEMORY
        )
    ));
    all.extend(commands);
    assert!(
        all.iter().all(|command| !matches!(
            command,
            Command::Store(StoreRequest::Save { key, value })
                if key == books::KEY
                    && !String::from_utf8_lossy(value).contains("ann 1 1 0 1 4 ")
        )),
        "the shelf never loses the marks kept before"
    );
}

/// V1589: a sync skipped for a memory past the cap compares nothing, so it
/// leaves the record of the last sync as it was: a mark deleted on pharos
/// afterwards is deleted on the reader, not pushed back as new.
#[test]
fn a_skipped_sync_keeps_the_record_so_a_later_delete_is_taken() {
    let memory = near_cap("at 0\n");
    let (mut runner, commands) = open_with(&memory);
    let (list, _) = asked(&commands, "/Annotations").expect("the list");
    let mut all = settle(&mut runner, commands, None);
    let mut commands = runner.task_outcome(list, ok(r#"{"Items":[],"TotalRecordCount":0}"#));
    // The three highlights are pushed; pharos lists them from then on.
    let mut highlights = Vec::new();
    while let Some((push, body)) = posted(&commands, "/Annotations") {
        highlights.push(format!(r#"{{"Id":{},{}"#, 5 + highlights.len(), &body[1..]));
        all.extend(commands);
        commands = runner.task_outcome(push, ok("{}"));
    }
    assert_eq!(highlights.len(), 3);
    all.extend(settle(&mut runner, commands, None));
    let record = saved_value(&all, "ann-b1").expect("the record of the first sync");
    assert!(record.contains("r:1.0-1.4 "), "{record}");
    let listed = |entries: &[String]| {
        format!(
            r#"{{"Items":[{}],"TotalRecordCount":{}}}"#,
            entries.join(","),
            entries.len()
        )
    };

    // A bookmark more passes the cap, and the leave sync is skipped.
    let commands = runner.action(action_id("reader-bookmark"));
    let mut all = settle(&mut runner, commands, None);
    let commands = runner.action(ActionId::BACK);
    let (list, _) = asked(&commands, "/Users/u1/Items/b1/Annotations").expect("the leave sync");
    all.extend(settle(&mut runner, commands, Some(&record)));
    let commands = runner.task_outcome(list, ok(&listed(&highlights)));
    assert!(logged(&commands, "trigger=leave outcome=skipped"));
    assert!(logged(
        &commands,
        "pharos: annotation sync record book=b1 outcome=kept reason=sync skipped: \
         the book's memory of"
    ));
    all.extend(settle(&mut runner, commands, None));
    let record = saved_value(&all, "ann-b1").unwrap_or(record);

    // The first highlight is deleted on pharos. The reader starts again with
    // the memory it kept, which fits.
    let (mut runner, commands) = open_with(&memory);
    let (list, _) = asked(&commands, "/Annotations").expect("the list");
    let mut all = settle(&mut runner, commands, Some(&record));
    let commands = runner.task_outcome(list, ok(&listed(&highlights[1..])));
    assert!(
        posted(&commands, "/Annotations").is_none(),
        "the deleted mark is not pushed back"
    );
    all.extend(settle(&mut runner, commands, None));
    assert!(logged(
        &all,
        "trigger=open outcome=synced pushed=0 pulled=0"
    ));
    let shelf = saved_value(&all, books::KEY).expect("the shelf kept");
    assert!(
        !shelf.contains("ann 1 1 0 1 4 "),
        "the mark is deleted on the reader"
    );
}

/// V1589: a bookmark taken away and put back while the shelf write without
/// it is out leaves the shelf as the store last kept it; the store holds
/// the write without it once that lands, so the record waits for the next
/// write, which holds the mark, rather than being kept at once.
#[test]
fn a_mark_put_back_while_a_shelf_write_is_out_waits_for_the_next() {
    let memory =
        String::from_utf8(kobo_read::Memory::decode(b"at 0\nmark 0\n").encode()).expect("text");
    let (mut runner, commands) = open_with(&memory);
    let (list, _) = asked(&commands, "/Annotations").expect("the list");
    let mut before = sync::Record::new("u1");
    before.keys.insert("b:0".to_owned(), sync::fingerprint(""));
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: Some(before.encode()),
    });
    let taken = runner.action(action_id("reader-bookmark"));
    assert!(
        saved_value(&taken, books::KEY).is_some_and(|m| !m.contains("mark 0")),
        "write 1, without the mark"
    );
    let put_back = runner.action(action_id("reader-bookmark"));
    assert!(
        saved_value(&put_back, books::KEY).is_none(),
        "waits for write 1"
    );
    let commands = runner.task_outcome(
        list,
        ok(r#"{"Items":[{"Id":8,"Kind":"Bookmark","Locator":"kobo:b:0"}],"TotalRecordCount":1}"#),
    );
    assert!(logged(&commands, "trigger=open outcome=synced"));
    assert!(
        saved_value(&commands, "ann-b1").is_none(),
        "not while write 1, without the mark, is out"
    );
    let commands = land_shelf(&mut runner, taken);
    assert!(
        saved_value(&commands, books::KEY).is_some_and(|m| m.contains("mark 0")),
        "write 2, with the mark"
    );
    let record = saved_value(&commands, "ann-b1").expect("kept once write 2 lands");
    assert!(record.contains("b:0 "), "{record}");
    assert!(logged(
        &commands,
        "pharos: annotation sync record book=b1 outcome=kept reason=shelf write 2 \
         holding its marks landed"
    ));
}

/// Whether `commands` ask the store to forget `b1`'s sync record.
fn forgets_record(commands: &[Command]) -> bool {
    commands.iter().any(|command| {
        matches!(
            command,
            Command::Store(StoreRequest::Forget { key }) if key == "ann-b1"
        )
    })
}

/// V1589: a mark the open sync pulled, its record still waiting on the shelf
/// write, is deleted on pharos before the reader leaves the book: the leave
/// sync compares with the waiting record, so the mark is taken away here and
/// not pushed back.
#[test]
fn a_pulled_mark_deleted_before_its_record_is_kept_is_taken_away() {
    let (mut runner, opened) = open_with("at 0\n");
    let (list, _) = asked(&opened, "/Annotations").expect("the list");
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: None,
    });
    let first = runner.action(action_id("reader-larger"));
    assert!(saved_value(&first, books::KEY).is_some(), "write 1");
    let _ = runner.task_outcome(
        list,
        ok(r#"{"Items":[{"Id":4,"Kind":"Bookmark","Locator":"kobo:b:2"}],"TotalRecordCount":1}"#),
    );
    let commands = runner.action(ActionId::BACK);
    let (list, _) = asked(&commands, "/Users/u1/Items/b1/Annotations").expect("the leave sync");
    let second = runner.store_result(StoreResult::Saved {
        key: books::KEY.to_owned(),
    });
    assert!(
        saved_value(&second, books::KEY).is_some_and(|m| m.contains("mark 2")),
        "write 2, holding the pulled mark, is out"
    );
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: None,
    });
    let commands = runner.task_outcome(list, ok(r#"{"Items":[],"TotalRecordCount":0}"#));
    assert!(
        posted(&commands, "/Annotations").is_none(),
        "the deleted mark is not pushed back"
    );
    assert!(logged(
        &commands,
        "pharos: annotation sync record book=b1 outcome=compared reason=this session's \
         record of 1 marks is newer than the store's of none"
    ));
    assert!(logged(
        &commands,
        "trigger=leave outcome=synced pushed=0 pulled=0 removed=1 removed_here=1"
    ));
    assert!(saved_value(&commands, "ann-b1").is_none(), "still waiting");
    let all = land_shelf(&mut runner, second);
    let shelf = saved_value(&all, books::KEY).expect("the shelf without the mark");
    assert!(!shelf.contains("mark 2"), "{shelf}");
    let record = saved_value(&all, "ann-b1").expect("the record");
    assert!(!record.contains("b:2 "), "{record}");
}

/// V1589: a book whose memory was refused as too big, opened again, is the
/// memory kept before, which fits: its marks are synced again.
#[test]
fn reopening_after_a_refused_memory_syncs_again() {
    let memory = near_cap("at 0\n");
    let (mut runner, commands) = open_with(&memory);
    let (list, _) = asked(&commands, "/Annotations").expect("the list");
    let _ = settle(&mut runner, commands, None);
    let _ = runner.task_outcome(list, TaskOutcome::Failed(TaskError::Offline));
    let commands = runner.action(action_id("reader-bookmark"));
    assert!(logged(&commands, "outcome=refused bytes="));
    let _ = settle(&mut runner, commands, None);
    let commands = runner.action(ActionId::BACK);
    let (list, _) = asked(&commands, "/Annotations").expect("the leave sync");
    let _ = settle(&mut runner, commands, None);
    let commands = runner.task_outcome(list, TaskOutcome::Failed(TaskError::Offline));
    let _ = settle(&mut runner, commands, None);

    let mut all = runner.action(action_id("book-0"));
    all.extend(runner.action(action_id("book-read")));
    all.extend(runner.store_result(StoreResult::ShelfRead {
        name: "book-b1.txt".to_owned(),
        offset: 0,
        size: u32::try_from(PROSE.len()).expect("small"),
        bytes: PROSE.as_bytes().to_vec(),
    }));
    assert!(logged(
        &all,
        "pharos: book memory book=b1 outcome=restored bytes="
    ));
    let (list, _) = asked(&all, "/Annotations").expect("the open sync");
    let _ = settle(&mut runner, all, None);
    let commands = runner.task_outcome(list, ok(r#"{"Items":[],"TotalRecordCount":0}"#));
    assert!(
        posted(&commands, "/Annotations").is_some(),
        "the kept marks are pushed, not skipped"
    );
}

/// V1589: a range from pharos that selects nothing is not taken: `kobo-read`
/// would drop it at the next open, and the sync after would delete it on
/// pharos. It is counted refused and logged, and kept in no record.
#[test]
fn an_empty_range_from_pharos_is_refused() {
    let (mut runner, commands) = open_with("at 0\n");
    let (list, _) = asked(&commands, "/Annotations").expect("the list");
    // A record that names it, as a reader that took it would have kept.
    let mut before = sync::Record::new("u1");
    before
        .keys
        .insert("r:1.2-1.2".to_owned(), sync::fingerprint(""));
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: Some(before.encode()),
    });
    let commands = runner.task_outcome(
        list,
        ok(
            r#"{"Items":[{"Id":8,"Kind":"Highlight","Locator":"kobo:r:1.2",
            "EndLocator":"kobo:r:1.2"}],"TotalRecordCount":1}"#,
        ),
    );
    assert!(posted(&commands, "/Delete").is_none(), "kept on pharos");
    assert!(
        saved_value(&commands, books::KEY).is_none(),
        "nothing applied"
    );
    assert!(logged(
        &commands,
        "pharos: annotation sync mark book=b1 mark=r:1.2-1.2 outcome=refused reason=empty range"
    ));
    assert!(logged(
        &commands,
        "outcome=partial pushed=0 pulled=0 removed=0 removed_here=0 removed_there=0 refused=1"
    ));
}

/// An empty range no record names is refused and not recorded.
#[test]
fn a_new_empty_range_is_not_recorded() {
    let (mut runner, commands) = open_with("at 0\n");
    let (list, _) = asked(&commands, "/Annotations").expect("the list");
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: None,
    });
    let commands = runner.task_outcome(
        list,
        ok(
            r#"{"Items":[{"Id":8,"Kind":"Highlight","Locator":"kobo:r:1.2",
            "EndLocator":"kobo:r:1.2"}],"TotalRecordCount":1}"#,
        ),
    );
    assert!(logged(&commands, "refused=1"));
    let all = settle(&mut runner, commands, None);
    let record = saved_value(&all, "ann-b1").expect("the record");
    assert!(!record.contains("r:1.2"), "{record}");
}

/// V1589: another account's record is forgotten only once the shelf write
/// holding this account's memory has landed: a reader that dies before then
/// opens the book as the first account's, record and marks together.
#[test]
fn another_accounts_record_is_forgotten_once_the_handoff_is_written() {
    let (mut runner, commands) = open_as("at 0\nmark 1\n", "someone-else");
    assert!(!forgets_record(&commands), "not while the shelf is theirs");
    let shelf = saved_value(&commands, books::KEY).expect("the handoff is written");
    let decoded = books::Shelf::decode(shelf.as_bytes()).unwrap_or_default();
    let saved = decoded.get("b1").cloned().expect("b1");
    assert_eq!(saved.owner, "u1");
    assert!(!saved.memory.contains("mark 1"), "{}", saved.memory);
    assert!(logged(
        &commands,
        "pharos: annotation sync record book=b1 outcome=kept reason=waits for shelf write 1"
    ));
    let commands = runner.store_result(StoreResult::Saved {
        key: books::KEY.to_owned(),
    });
    assert!(forgets_record(&commands));
    assert!(logged(
        &commands,
        "pharos: annotation sync record book=b1 outcome=forgotten reason=shelf write 1"
    ));
}

/// V1589: a handoff write that fails keeps the first account's record. This
/// account's record then waits for a write that lands, and the first one's
/// is forgotten just before it is kept.
#[test]
fn a_failed_handoff_write_keeps_the_other_accounts_record() {
    let (mut runner, commands) = open_as("at 0\nmark 1\n", "someone-else");
    let (list, _) = asked(&commands, "/Annotations").expect("the list");
    let commands = runner.store_result(StoreResult::Denied(kobo_sdk::StoreError::TooFull));
    assert!(!forgets_record(&commands), "their shelf record stands");
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: None,
    });
    let ended = runner.task_outcome(list, ok(r#"{"Items":[],"TotalRecordCount":0}"#));
    assert!(saved_value(&ended, books::KEY).is_some(), "written again");
    assert!(
        saved_value(&ended, "ann-b1").is_none() && !forgets_record(&ended),
        "their record stays until a write lands"
    );
    let commands = runner.store_result(StoreResult::Saved {
        key: books::KEY.to_owned(),
    });
    let forget = commands.iter().position(|command| {
        matches!(command, Command::Store(StoreRequest::Forget { key }) if key == "ann-b1")
    });
    let keep = commands.iter().position(|command| {
        matches!(command, Command::Store(StoreRequest::Save { key, .. }) if key == "ann-b1")
    });
    assert!(
        forget.is_some() && keep.is_some() && forget < keep,
        "forgotten, then this account's kept: {forget:?} {keep:?}"
    );
}

/// A memory with one highlight from 1.0 to 1.5 holding `note`.
fn memory_with_note(note: &str) -> String {
    let mut memory = kobo_read::Memory::default();
    let at = |offset| kobo_read::TextPosition { block: 1, offset };
    memory.annotations.insert(
        1,
        kobo_read::Annotation {
            id: 1,
            range: kobo_read::TextRange {
                start: at(0),
                end: at(5),
            },
            note: Some(note.to_owned()),
        },
    );
    memory.next_annotation_id = 2;
    String::from_utf8(memory.encode()).expect("text")
}

/// Pharos's rows 9 and 12 of the range 1.0 to 1.5, with these notes.
fn two_rows(first: &str, second: &str) -> String {
    let row = |id: u64, note: &str| {
        format!(
            r#"{{"Id":{id},"Kind":"Highlight","Locator":"kobo:r:1.0","EndLocator":"kobo:r:1.5","Note":"{note}"}}"#
        )
    };
    format!(
        r#"{{"Items":[{},{}],"TotalRecordCount":2}}"#,
        row(9, first),
        row(12, second)
    )
}

/// A record holding the highlight of [`memory_with_note`] with `note`.
fn record_with_note(note: &str) -> Vec<u8> {
    let mut record = sync::Record::new("u1");
    record
        .keys
        .insert("r:1.0-1.5".to_owned(), sync::fingerprint(note));
    record.encode()
}

/// V1589: two rows of one range with different notes, the reader agreeing
/// with the first and nothing edited here: neither row is written.
#[test]
fn another_rows_note_is_not_rewritten_without_an_edit_here() {
    let (mut runner, commands) = open_with(&memory_with_note("mine"));
    let (list, _) = asked(&commands, "/Annotations").expect("the list");
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: Some(record_with_note("mine")),
    });
    let commands = runner.task_outcome(list, ok(&two_rows("mine", "written elsewhere")));
    assert!(posted(&commands, "/Annotations").is_none(), "no note sent");
    assert!(logged(&commands, "trigger=open outcome=synced pushed=0"));
    assert!(logged(&commands, "conflicts=0 kept_apart=1 reason=in step"));
}

/// Pharos holds rows 9 and 12 with "old" and the reader "new": the sync
/// sends both, `fails` (9 or 12) refusing it. The record kept.
fn note_missing_one_row(fails: u64) -> (AppRunner<Pharos>, Vec<Command>, String) {
    let (mut runner, commands) = open_with(&memory_with_note("new"));
    let (list, _) = asked(&commands, "/Annotations").expect("the list");
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: Some(record_with_note("old")),
    });
    let mut commands = runner.task_outcome(list, ok(&two_rows("old", "old")));
    for row in [9, 12] {
        let (task, body) = posted(&commands, &format!("/Annotations/{row}")).expect("the row");
        assert_eq!(body, r#"{"Note":"new"}"#);
        let outcome = if row == fails {
            TaskOutcome::Failed(TaskError::NotFound)
        } else {
            ok("{}")
        };
        commands = runner.task_outcome(task, outcome);
    }
    let all = settle(&mut runner, commands, None);
    let record = saved_value(&all, "ann-b1").expect("the record");
    (runner, all, record)
}

/// Leaves the book, pharos then listing rows 9 and 12 with these notes.
fn leave_listing(
    runner: &mut AppRunner<Pharos>,
    record: &str,
    first: &str,
    second: &str,
) -> Vec<Command> {
    let commands = runner.action(ActionId::BACK);
    let (list, _) = asked(&commands, "/Annotations").expect("the leave sync");
    let _ = settle(runner, commands, Some(record));
    runner.task_outcome(list, ok(&two_rows(first, second)))
}

/// V1589: after a note missed one row, only that row is sent it again, and
/// once it takes it nothing is owed.
#[test]
fn a_note_that_missed_a_copy_is_retried_on_that_copy_only_and_then_cleared() {
    let (mut runner, _, record) = note_missing_one_row(12);
    assert_eq!(
        record.as_bytes(),
        [
            record_with_note("new"),
            format!("owes/r:1.0-1.5/12 {:08x}\n", sync::fingerprint("old")).into_bytes()
        ]
        .concat()
    );
    let commands = leave_listing(&mut runner, &record, "new", "old");
    assert!(posted(&commands, "/Annotations/9").is_none(), "9 has it");
    let (copy, body) = posted(&commands, "/Annotations/12").expect("sent again");
    assert_eq!(body, r#"{"Note":"new"}"#);
    let commands = runner.task_outcome(copy, ok("{}"));
    let all = settle(&mut runner, commands, None);
    let record = saved_value(&all, "ann-b1").expect("the record");
    assert_eq!(record.as_bytes(), record_with_note("new"));
}

/// V1589: the retry names the time pharos listed the row at, so another
/// reader's edit landing after the list is not overwritten: pharos answers
/// 409, and the row is still owed only while it holds what it held.
#[test]
fn a_retried_note_names_the_time_its_row_was_listed_at() {
    let (mut runner, _, record) = note_missing_one_row(12);
    let commands = runner.action(ActionId::BACK);
    let (list, _) = asked(&commands, "/Annotations").expect("the leave sync");
    let _ = settle(&mut runner, commands, Some(&record));
    let listed =
        two_rows("new", "old").replace(r#""Id":12,"#, r#""Id":12,"UpdatedAtMs":1766000000077,"#);
    let commands = runner.task_outcome(list, ok(&listed));
    let (copy, body) = posted(&commands, "/Annotations/12").expect("sent again");
    assert_eq!(body, r#"{"Note":"new","IfUpdatedAtMs":1766000000077}"#);
    // Another reader edited it after the list: refused, nothing written.
    let commands = runner.task_outcome(copy, TaskOutcome::Failed(TaskError::NotFound));
    let all = settle(&mut runner, commands, None);
    let record = saved_value(&all, "ann-b1").expect("the record");
    assert!(record.contains("owes/r:1.0-1.5/12 "), "{record}");
}

/// V1589: a row that missed a note and was then edited on another reader
/// is not sent the note again: the later edit stands, and nothing is owed.
#[test]
fn a_row_edited_elsewhere_after_missing_a_note_is_not_overwritten() {
    let (mut runner, _, record) = note_missing_one_row(12);
    let commands = leave_listing(&mut runner, &record, "new", "edited elsewhere");
    assert!(
        posted(&commands, "/Annotations/12").is_none(),
        "overwritten"
    );
    assert!(posted(&commands, "/Annotations/9").is_none(), "9 has it");
    assert!(logged(&commands, "kept_apart=1"));
    let all = settle(&mut runner, commands, None);
    let record = saved_value(&all, "ann-b1").expect("the record");
    assert_eq!(record.as_bytes(), record_with_note("new"));
}

/// V1589: the note reverted here after it missed a row is a change made
/// here: it goes to every row, and the newer note is not pulled back.
#[test]
fn a_note_reverted_after_missing_a_copy_reaches_pharos_and_is_not_pulled_back() {
    let (_, _, record) = note_missing_one_row(12);
    // The reader goes back to "old" before the next sync.
    let (mut runner, commands) = open_with(&memory_with_note("old"));
    let (list, _) = asked(&commands, "/Annotations").expect("the list");
    let _ = runner.store_result(StoreResult::Loaded {
        key: "ann-b1".to_owned(),
        value: Some(record.into_bytes()),
    });
    let mut commands = runner.task_outcome(list, ok(&two_rows("new", "old")));
    for row in [9, 12] {
        let (task, body) = posted(&commands, &format!("/Annotations/{row}")).expect("the row");
        assert_eq!(body, r#"{"Note":"old"}"#);
        commands = runner.task_outcome(task, ok("{}"));
    }
    assert!(logged(&commands, "outcome=synced pushed=2 pulled=0"));
    let all = settle(&mut runner, commands, None);
    let record = saved_value(&all, "ann-b1").expect("the record");
    assert_eq!(record.as_bytes(), record_with_note("old"));
}

/// V1589: when the first row is the one that missed, what it holds is the
/// old note, not a change to pull: it is sent the note again.
#[test]
fn a_note_that_missed_the_first_copy_is_sent_again_not_replaced_by_its_old_one() {
    let (mut runner, _, record) = note_missing_one_row(9);
    let commands = leave_listing(&mut runner, &record, "old", "new");
    let (_, body) = posted(&commands, "/Annotations/9").expect("sent again");
    assert_eq!(body, r#"{"Note":"new"}"#);
    assert!(posted(&commands, "/Annotations/12").is_none(), "12 has it");
}
