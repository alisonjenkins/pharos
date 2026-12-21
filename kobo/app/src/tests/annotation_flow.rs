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
    let record = books::Shelf {
        saved: vec![books::Saved {
            id: "b1".to_owned(),
            file: "book-b1.txt".to_owned(),
            size: PROSE.len(),
            memory: memory.to_owned(),
        }],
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
    let commands = runner.task_outcome(push, ok(r#"{"Id":9,"Kind":"Bookmark"}"#));
    let record = saved_value(&commands, "ann-b1").expect("the record");
    assert_eq!(record.lines().next(), Some("v1 u1"));
    assert!(
        record.contains("b:1 ") && record.contains("b:2 "),
        "{record}"
    );
    assert!(logged(
        &commands,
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
    let record = saved_value(&commands, "ann-b1").expect("the record");
    assert!(record.contains("b:2 ") && !record.contains("b:3 ") && !record.contains("b:5 "));
    assert!(
        !record.contains("b:7 "),
        "a refused push is sent again next time: {record}"
    );
    assert!(logged(
        &commands,
        "outcome=partial pushed=0 pulled=0 removed=2 removed_here=1 removed_there=1 refused=1"
    ));
    assert!(logged(&commands, "reason=pharos refused mark b:7"));

    // Leaving the book syncs again.
    let commands = runner.action(ActionId::BACK);
    assert!(asked(&commands, "/Users/u1/Items/b1/Annotations").is_some());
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
