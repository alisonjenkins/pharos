//! Search on the Music, Audiobooks and Books grids, typed on the reader's
//! keyboard (spec 051 FR-502, V1588).

use super::*;

const FOUND: &str = r#"{"Items":[
    {"Id":"al2","Name":"Second Album","AlbumArtist":"Band"}
],"TotalRecordCount":1}"#;

/// V1588: the shelf's Search opens the keyboard, asks pharos with
/// `searchTerm`, shows what it found as the same grid in one draw, logs the
/// length and the count (never the words), and Back is the whole shelf
/// again without asking pharos for it.
#[test]
fn a_shelf_search_asks_pharos_and_back_returns_to_the_whole_shelf() {
    let (mut runner, commands) = shelf();
    let screen = screen_text(&last_screen(&commands).expect("the shelf"));
    assert!(screen.contains("Search"), "{screen}");
    let commands = runner.action(action_id("search"));
    let screen = screen_text(&last_screen(&commands).expect("the field"));
    assert!(screen.contains("Search Music"), "{screen}");
    let commands = runner.type_text("  second  ");
    let (found, task) = asked(&commands, "searchTerm=second").expect("a search");
    let Task::Fetch { url, .. } = task else {
        panic!("a search is a GET");
    };
    assert!(
        url.contains("ParentId=lib-music") && url.contains("StartIndex=0"),
        "{url}"
    );
    let commands = runner.task_outcome(found, ok(FOUND));
    let screen = screen_text(&last_screen(&commands).expect("the results"));
    assert!(screen.contains("Second Album"), "{screen}");
    assert!(!screen.contains("First Album"), "{screen}");
    assert!(
        screen.contains("\u{201c}second\u{201d} · 1 albums"),
        "{screen}"
    );
    assert!(logged(
        &commands,
        "pharos: search kind=music query_len=6 results=1 outcome=found reason=pharos answered"
    ));
    assert!(!logged(&commands, "query=second"));

    let commands = runner.action(ActionId::BACK);
    assert!(asked(&commands, "/Items?").is_none(), "the shelf was kept");
    let screen = screen_text(&last_screen(&commands).expect("the shelf"));
    assert!(
        screen.contains("First Album") && screen.contains("Second Album"),
        "{screen}"
    );
    assert!(screen.contains("Music · 2 albums"), "{screen}");
}

/// Back from a search still on its way cancels it, so its answer never
/// lands on the whole shelf.
#[test]
fn back_from_a_search_on_its_way_cancels_it() {
    let (mut runner, _) = shelf();
    let _ = runner.action(action_id("search"));
    let commands = runner.type_text("second");
    let (found, _) = asked(&commands, "searchTerm=second").expect("a search");
    let commands = runner.action(ActionId::BACK);
    assert!(commands
        .iter()
        .any(|command| matches!(command, Command::Cancel(id) if *id == found)));
    let screen = screen_text(&last_screen(&commands).expect("the shelf"));
    assert!(screen.contains("Music · 2 albums"), "{screen}");
}

#[test]
fn a_search_that_finds_nothing_says_so_and_offers_another() {
    let (mut runner, _) = shelf();
    let _ = runner.action(action_id("search"));
    let commands = runner.type_text("zzz");
    let (found, _) = asked(&commands, "searchTerm=zzz").expect("a search");
    let commands = runner.task_outcome(found, ok(r#"{"Items":[],"TotalRecordCount":0}"#));
    let screen = screen_text(&last_screen(&commands).expect("the answer"));
    assert!(screen.contains("No albums match"), "{screen}");
    assert!(logged(&commands, "results=0 outcome=empty"));
}

/// Offline, the albums loaded here are searched, with the offline notice.
#[test]
fn an_offline_shelf_search_looks_through_what_is_loaded() {
    let (mut runner, _) = shelf();
    let _ = runner.action(action_id("search"));
    let commands = runner.type_text("first");
    let (found, _) = asked(&commands, "searchTerm=first").expect("a search");
    let commands = runner.task_outcome(found, TaskOutcome::Failed(TaskError::Offline));
    let screen = screen_text(&last_screen(&commands).expect("the results"));
    assert!(
        screen.contains("First Album") && !screen.contains("Second Album"),
        "{screen}"
    );
    assert!(screen.contains("offline"), "{screen}");
    assert!(logged(
        &commands,
        "pharos: search kind=music query_len=5 results=1 outcome=offline reason=task error Offline"
    ));
}

#[test]
fn a_failed_shelf_search_says_why_and_logs_it() {
    let (mut runner, _) = shelf();
    let _ = runner.action(action_id("search"));
    let commands = runner.type_text("first");
    let (found, _) = asked(&commands, "searchTerm=first").expect("a search");
    let commands = runner.task_outcome(found, TaskOutcome::Failed(TaskError::TimedOut));
    let screen = screen_text(&last_screen(&commands).expect("the problem"));
    assert!(screen.contains("could not search (TimedOut)"), "{screen}");
    assert!(logged(
        &commands,
        "outcome=failed reason=task error TimedOut"
    ));
}

const BOOKS: &str = r#"{"Items":[
    {"Id":"b1","Name":"Synthetic Voyage","Path":"/b/one.txt",
     "People":[{"Name":"Author Alpha","Type":"Author"}]},
    {"Id":"b2","Name":"Synthetic Harbour","Path":"/b/two.txt",
     "People":[{"Name":"Author Beta","Type":"Author"}]}
],"TotalRecordCount":2}"#;

/// The Books list, with `b1` downloaded.
fn books_with_one_here() -> AppRunner<Pharos> {
    let record = books::Shelf {
        saved: vec![books::Saved {
            id: "b1".to_owned(),
            file: "book-b1.txt".to_owned(),
            size: 10,
            memory: String::new(),
            owner: String::new(),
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
    let _ = runner.task_outcome(list, ok(BOOKS));
    runner
}

/// V1588: a Books search asks pharos with `searchTerm` beside the filters,
/// the list shows what it found, and Back lists every book again.
#[test]
fn a_books_search_narrows_the_list_and_back_lists_them_all() {
    let mut runner = books_with_one_here();
    let commands = runner.action(action_id("books-search"));
    let screen = screen_text(&last_screen(&commands).expect("the field"));
    assert!(screen.contains("Search Books"), "{screen}");
    let commands = runner.type_text("beta");
    let (found, _) = asked(&commands, "searchTerm=beta").expect("a search");
    let results = r#"{"Items":[
        {"Id":"b2","Name":"Synthetic Harbour","Path":"/b/two.txt",
         "People":[{"Name":"Author Beta","Type":"Author"}]}
    ],"TotalRecordCount":1}"#;
    let commands = runner.task_outcome(found, ok(results));
    let screen = screen_text(&last_screen(&commands).expect("the results"));
    assert!(
        screen.contains("Synthetic Harbour") && !screen.contains("Synthetic Voyage"),
        "{screen}"
    );
    assert!(screen.contains("\u{201c}beta\u{201d} · 1"), "{screen}");
    assert!(logged(
        &commands,
        "pharos: search kind=books query_len=4 results=1 outcome=found reason=pharos answered"
    ));
    let commands = runner.action(ActionId::BACK);
    let (all, task) = asked(&commands, "IncludeItemTypes=Book").expect("the whole list");
    let Task::Fetch { url, .. } = task else {
        panic!("a GET");
    };
    assert!(!url.contains("searchTerm"), "{url}");
    let commands = runner.task_outcome(all, ok(BOOKS));
    let screen = screen_text(&last_screen(&commands).expect("the list"));
    assert!(screen.contains("Synthetic Voyage"), "{screen}");
}

/// Offline, only the books on this reader are searched, by title and author.
#[test]
fn an_offline_books_search_finds_only_what_is_downloaded() {
    let mut runner = books_with_one_here();
    let _ = runner.action(action_id("books-search"));
    let commands = runner.type_text("synthetic");
    let (found, _) = asked(&commands, "searchTerm=synthetic").expect("a search");
    let commands = runner.task_outcome(found, TaskOutcome::Failed(TaskError::Offline));
    let screen = screen_text(&last_screen(&commands).expect("the results"));
    assert!(
        screen.contains("Synthetic Voyage"),
        "the downloaded one: {screen}"
    );
    assert!(
        !screen.contains("Synthetic Harbour"),
        "not on the reader: {screen}"
    );
    assert!(screen.contains("offline"), "{screen}");
    assert!(logged(
        &commands,
        "pharos: search kind=books query_len=9 results=1 outcome=offline"
    ));
    // The author is searched too.
    let _ = runner.action(ActionId::BACK);
    let _ = runner.action(action_id("books-search"));
    let commands = runner.type_text("alpha");
    let (found, _) = asked(&commands, "searchTerm=alpha").expect("a search");
    let commands = runner.task_outcome(found, TaskOutcome::Failed(TaskError::Offline));
    let screen = screen_text(&last_screen(&commands).expect("the results"));
    assert!(screen.contains("Synthetic Voyage"), "{screen}");
}

#[test]
fn the_search_screens_fit_the_smallest_reader() {
    let mut screens = Vec::new();
    let (mut runner, commands) = shelf();
    screens.extend(last_screen(&commands));
    screens.extend(last_screen(&runner.action(action_id("search"))));
    let commands = runner.type_text("a very long search for something that is not there at all");
    let (found, _) = asked(&commands, "searchTerm=").expect("a search");
    screens.extend(last_screen(&runner.task_outcome(found, ok(FOUND))));
    let mut runner = books_with_one_here();
    screens.extend(last_screen(&runner.action(action_id("books-search"))));
    let commands = runner.type_text("synthetic");
    let (found, _) = asked(&commands, "searchTerm=").expect("a search");
    screens.extend(last_screen(
        &runner.task_outcome(found, TaskOutcome::Failed(TaskError::Offline)),
    ));
    assert_eq!(screens.len(), 5);
    for (index, screen) in screens.iter().enumerate() {
        let problems = screen.validate(&CLARA_BW_METRICS);
        assert!(problems.is_empty(), "screen {index}: {problems:?}");
    }
}
