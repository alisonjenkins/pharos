//! Choosing the server (spec 051 FR-901): the address screen, and Change
//! server in the home menu.

use super::*;
use kobo_sdk::keyboard::testing::{asked as asked_field, cancel_text, type_text};

/// A runner that has started with nothing saved and no server built in.
fn asking() -> (AppRunner<Pharos>, Vec<Command>) {
    let mut runner = AppRunner::new(Pharos::default());
    let started = runner.start();
    assert!(
        started.iter().any(|command| matches!(
            command,
            Command::Store(StoreRequest::Load { key }) if key == SERVER_KEY
        )),
        "the saved server is read first"
    );
    let commands = runner.store_result(StoreResult::Loaded {
        key: SERVER_KEY.to_owned(),
        value: None,
    });
    (runner, commands)
}

/// Types `text` into the open field, returning what the app asked for next.
fn type_into(runner: &mut AppRunner<Pharos>, text: &str) -> Vec<Command> {
    let mut context = runner.context();
    type_text(runner.app_mut(), &mut context, text);
    context.take_commands()
}

fn saved(commands: &[Command], key: &str) -> Option<Vec<u8>> {
    commands.iter().find_map(|command| match command {
        Command::Store(StoreRequest::Save { key: saved, value }) if saved == key => {
            Some(value.clone())
        }
        _ => None,
    })
}

/// Answers every store request among `commands`, in order, and those the
/// answers ask for in turn: each save of `denied` refused as unwritable,
/// every other request as done. Returns every command on the way.
fn answer_stores(
    runner: &mut AppRunner<Pharos>,
    commands: Vec<Command>,
    denied: Option<&str>,
) -> Vec<Command> {
    let mut all = Vec::new();
    let mut waiting: std::collections::VecDeque<Command> = commands.into();
    while let Some(command) = waiting.pop_front() {
        all.push(command.clone());
        let Command::Store(request) = command else {
            continue;
        };
        let result = match request {
            StoreRequest::Save { key, .. } if Some(key.as_str()) == denied => {
                StoreResult::Denied(kobo_sdk::StoreError::Unwritable)
            }
            StoreRequest::Save { key, .. } => StoreResult::Saved { key },
            StoreRequest::Load { key } => StoreResult::Loaded { key, value: None },
            StoreRequest::Forget { key } => StoreResult::Forgotten { key },
            StoreRequest::ShelfRemove { name } => StoreResult::ShelfRemoved { name },
            _ => continue,
        };
        waiting.extend(runner.store_result(result));
    }
    all
}

/// [`answer_stores`] for every store request a keyboard answer leads to,
/// which the keyboard's test helper hands the app outside the runner:
/// delivered to the app directly, as the runner would route them. Saves
/// are kept (each of `denied` refused), loads read nothing (the download
/// index reads as `index`), and shelf removals are done.
fn answer_directly(
    runner: &mut AppRunner<Pharos>,
    commands: Vec<Command>,
    denied: Option<&str>,
    index: Option<&[u8]>,
) -> Vec<Command> {
    let mut all = Vec::new();
    let mut waiting: std::collections::VecDeque<Command> = commands.into();
    while let Some(command) = waiting.pop_front() {
        all.push(command.clone());
        let mut context = runner.context();
        match command {
            Command::Store(StoreRequest::Save { key, .. }) => {
                let result = if Some(key.as_str()) == denied {
                    StoreResult::Denied(kobo_sdk::StoreError::Unwritable)
                } else {
                    StoreResult::Saved { key: key.clone() }
                };
                runner.app_mut().on_save(&mut context, &key, result);
            }
            Command::Store(StoreRequest::Load { key }) => {
                let value = if key == books::KEY {
                    index.map(<[u8]>::to_vec)
                } else {
                    None
                };
                let result = StoreResult::Loaded {
                    key: key.clone(),
                    value,
                };
                runner.app_mut().on_load(&mut context, &key, result);
            }
            Command::Store(StoreRequest::ShelfRemove { name }) => {
                let result = StoreResult::ShelfRemoved { name: name.clone() };
                runner.app_mut().on_shelf(&mut context, &name, result);
            }
            _ => continue,
        }
        waiting.extend(context.take_commands());
    }
    all
}

/// A download index holding one book, `bk1.epub`.
fn one_book() -> Vec<u8> {
    books::Shelf {
        saved: vec![books::Saved {
            id: "bk1".to_owned(),
            file: "bk1.epub".to_owned(),
            size: 10,
            memory: String::new(),
            owner: String::new(),
            aside: String::new(),
        }],
        ..books::Shelf::default()
    }
    .encode()
}

fn removed(commands: &[Command], file: &str) -> bool {
    commands.iter().any(|command| {
        matches!(command, Command::Store(StoreRequest::ShelfRemove { name }) if name == file)
    })
}

/// Where `key`'s first save is among `commands`.
fn save_at(commands: &[Command], key: &str) -> Option<usize> {
    commands.iter().position(|command| {
        matches!(command, Command::Store(StoreRequest::Save { key: saved, .. }) if saved == key)
    })
}

fn forgot(commands: &[Command], key: &str) -> bool {
    commands.iter().any(|command| {
        matches!(command, Command::Store(StoreRequest::Forget { key: gone }) if gone == key)
    })
}

#[test]
fn with_no_server_the_first_screen_asks_for_one() {
    if BUILD_SERVER.is_some() {
        return; // a build that names its server never asks first
    }
    let (_, commands) = asking();
    let screen = last_screen(&commands).expect("a screen");
    assert!(screen_text(&screen).contains("Your Pharos server address"));
    assert!(!screen_text(&screen).contains("Quick Connect"));
    assert!(spawns(&commands).is_empty(), "nothing is asked of a server");
    assert!(screen.validate(&CLARA_BW_METRICS).is_empty());
}

#[test]
fn a_saved_server_is_used_and_the_account_is_read_next() {
    let mut runner = AppRunner::new(Pharos::default());
    let _ = runner.start();
    let commands = runner.store_result(StoreResult::Loaded {
        key: SERVER_KEY.to_owned(),
        value: Some(b"https://saved.test".to_vec()),
    });
    assert!(commands.iter().any(|command| matches!(
        command,
        Command::Store(StoreRequest::Load { key }) if key == ACCOUNT_KEY
    )));
    let commands = runner.store_result(StoreResult::Loaded {
        key: ACCOUNT_KEY.to_owned(),
        value: None,
    });
    assert!(asked(&commands, "https://saved.test/QuickConnect/Initiate").is_some());
}

#[test]
fn a_good_address_is_saved_and_goes_on_to_sign_in() {
    if BUILD_SERVER.is_some() {
        return;
    }
    let (mut runner, _) = asking();
    let commands = runner.action(action_id(TYPE_SERVER));
    assert!(asked_field(&commands).is_some(), "the keyboard is raised");
    let commands = type_into(&mut runner, " HTTPS://Pharos.Example/ ");
    // The download index is read first; nothing is saved before it.
    assert!(commands.iter().any(|command| matches!(
        command,
        Command::Store(StoreRequest::Load { key }) if key == books::KEY
    )));
    assert!(saved(&commands, ACCOUNT_KEY).is_none());
    assert!(saved(&commands, SERVER_KEY).is_none());
    let commands = answer_directly(&mut runner, commands, None, None);
    // The emptied index, then the saved account, then the address.
    let index = save_at(&commands, books::KEY).expect("the index is kept");
    let account = save_at(&commands, ACCOUNT_KEY).expect("the account is cleared");
    let server = save_at(&commands, SERVER_KEY).expect("the address is kept");
    assert!(
        index < account && account < server,
        "{index} {account} {server}"
    );
    assert_eq!(saved(&commands, ACCOUNT_KEY), Some(Vec::new()));
    assert_eq!(
        saved(&commands, SERVER_KEY),
        Some(b"https://Pharos.Example".to_vec())
    );
    assert!(asked(&commands, "https://Pharos.Example/QuickConnect/Initiate").is_some());
}

/// review finding 5081309921: a legacy reader's downloads, from whatever
/// server it used before, go before an address is kept, so the next server
/// never sees books it did not send. Disarm check (run once, went red):
/// with `commit_server` clearing the account at once, as before, no book
/// was removed.
#[test]
fn keeping_an_address_removes_the_downloads_already_there() {
    if BUILD_SERVER.is_some() {
        return;
    }
    let (mut runner, _) = asking();
    let _ = runner.action(action_id(TYPE_SERVER));
    let commands = type_into(&mut runner, "https://pharos.example");
    let commands = answer_directly(&mut runner, commands, None, Some(&one_book()));
    assert!(removed(&commands, "bk1.epub"), "the book goes");
    let key = sync::record_key("bk1").expect("a record key");
    assert!(forgot(&commands, &key), "the book's sync record goes");
    assert_eq!(
        saved(&commands, books::KEY).map(|bytes| books::Shelf::decode(&bytes)),
        Some(Some(books::Shelf::default())),
        "the emptied index is kept"
    );
    let index = save_at(&commands, books::KEY).expect("index saved");
    let server = save_at(&commands, SERVER_KEY).expect("address saved");
    assert!(index < server, "the books go before the address is kept");
}

/// review finding 5081309930: an index that cannot be read cannot have its
/// books removed, so the address is not kept: the change holds on the
/// address screen and says why. Disarm check (run once, went red): with an
/// unreadable index treated as emptied, the address was kept.
#[test]
fn an_unreadable_download_index_holds_the_change() {
    if BUILD_SERVER.is_some() {
        return;
    }
    let (mut runner, _) = asking();
    let _ = runner.action(action_id(TYPE_SERVER));
    let commands = type_into(&mut runner, "https://pharos.example");
    let commands = answer_directly(&mut runner, commands, None, Some(b"not an index"));
    assert!(saved(&commands, SERVER_KEY).is_none(), "no address kept");
    assert!(saved(&commands, ACCOUNT_KEY).is_none());
    assert!(saved(&commands, books::KEY).is_none(), "the index is kept");
    assert!(spawns(&commands).is_empty());
    let screen = last_screen(&commands).expect("the address screen");
    let text = screen_text(&screen);
    assert!(text.contains("could not be removed"), "{text}");
    assert!(text.contains("Your Pharos server address"), "{text}");
    assert!(runner.app_mut().changing.is_none());

    // Once the storage recovers, trying again reads the index again and
    // goes on (review finding 5081772515). Disarm check (run once, went
    // red): without the reread, the second try was held as the first.
    let _ = runner.action(action_id(TYPE_SERVER));
    let commands = type_into(&mut runner, "https://pharos.example");
    let commands = answer_directly(&mut runner, commands, None, Some(&one_book()));
    assert!(removed(&commands, "bk1.epub"), "the book goes");
    assert_eq!(
        saved(&commands, SERVER_KEY),
        Some(b"https://pharos.example".to_vec())
    );
}

/// review finding 5080808564: an address is kept only after the saved
/// account is cleared, so an account a legacy reader held with no server is
/// never read against the new one; a refused clear keeps no address.
/// Disarm check (run once, went red): with `typed_server` saving the
/// address at once, as before, the address was saved with the account in
/// place.
#[test]
fn an_address_is_kept_only_once_the_saved_account_is_cleared() {
    if BUILD_SERVER.is_some() {
        return;
    }
    let (mut runner, _) = asking();
    let _ = runner.action(action_id(TYPE_SERVER));
    let commands = type_into(&mut runner, "https://pharos.example");
    let commands = answer_directly(&mut runner, commands, Some(ACCOUNT_KEY), None);
    assert!(saved(&commands, SERVER_KEY).is_none(), "no address kept");
    assert!(spawns(&commands).is_empty(), "nothing asked of it");
    let screen = last_screen(&commands).expect("the address screen");
    assert!(screen_text(&screen).contains("could not keep the address"));
}

/// A change that stopped before an address was kept asks again at the next
/// start, rather than falling back to any server.
#[test]
fn a_pending_change_asks_again_at_start() {
    let mut runner = AppRunner::new(Pharos::default());
    let _ = runner.start();
    let commands = runner.store_result(StoreResult::Loaded {
        key: SERVER_KEY.to_owned(),
        value: Some(ASK_SERVER.as_bytes().to_vec()),
    });
    let screen = last_screen(&commands).expect("a screen");
    assert!(screen_text(&screen).contains("Your Pharos server address"));
    assert!(spawns(&commands).is_empty());
    assert!(!commands.iter().any(|command| matches!(
        command,
        Command::Store(StoreRequest::Load { key }) if key == ACCOUNT_KEY
    )));
}

#[test]
fn a_refused_address_stays_with_its_reason_and_saves_nothing() {
    if BUILD_SERVER.is_some() {
        return;
    }
    let (mut runner, _) = asking();
    let _ = runner.action(action_id(TYPE_SERVER));
    let commands = type_into(&mut runner, "http://pharos.example");
    assert!(saved(&commands, SERVER_KEY).is_none());
    assert!(spawns(&commands).is_empty());
    let screen = last_screen(&commands).expect("a screen");
    assert!(screen_text(&screen).contains("must start with https://"));
    // The text is back in the field to correct.
    assert!(runner.app_mut().entry.is_open());
    assert_eq!(runner.app_mut().entry.text(), "http://pharos.example");
}

#[test]
fn backing_out_of_the_keyboard_returns_to_the_address_screen() {
    if BUILD_SERVER.is_some() {
        return;
    }
    let (mut runner, _) = asking();
    let _ = runner.action(action_id(TYPE_SERVER));
    let mut context = runner.context();
    cancel_text(runner.app_mut(), &mut context);
    let screen = last_screen(&context.take_commands()).expect("a screen");
    assert!(screen_text(&screen).contains("Your Pharos server address"));
}

#[test]
fn change_server_asks_first_then_forgets_everything_and_asks_again() {
    let (mut runner, _) = home();
    let commands = runner.action(action_id("home-menu"));
    assert!(screen_text(&last_screen(&commands).expect("menu")).contains("Change server"));

    let commands = runner.action(action_id("change-server"));
    let screen = last_screen(&commands).expect("a confirm screen");
    assert!(screen_text(&screen).contains("Keep it"));
    assert!(
        !forgot(&commands, ACCOUNT_KEY),
        "nothing is lost before asking"
    );
    assert!(screen.validate(&CLARA_BW_METRICS).is_empty());

    // Keeping it goes home with the account intact.
    let commands = runner.action(action_id("server-keep"));
    assert!(screen_text(&last_screen(&commands).expect("home")).contains("Music"));
    assert!(!forgot(&commands, ACCOUNT_KEY));

    let _ = runner.store_result(StoreResult::Loaded {
        key: books::KEY.to_owned(),
        value: None,
    });
    let _ = runner.action(action_id("home-menu"));
    let _ = runner.action(action_id("change-server"));
    let commands = runner.action(action_id("server-change"));
    assert_eq!(saved(&commands, ACCOUNT_KEY), Some(Vec::new()));
    assert_eq!(
        saved(&commands, SERVER_KEY),
        Some(ASK_SERVER.as_bytes().to_vec())
    );
    // Nothing is removed until an address is kept.
    assert!(!forgot(&commands, books::KEY));
    // Not on the address screen until the store has kept both.
    let screen = last_screen(&commands).expect("a waiting screen");
    assert!(!screen_text(&screen).contains("Your Pharos server address"));
    let commands = answer_stores(&mut runner, commands, None);
    let screen = last_screen(&commands).expect("the address screen");
    assert!(screen_text(&screen).contains("Your Pharos server address"));
    assert!(screen.validate(&CLARA_BW_METRICS).is_empty());
    assert!(runner.app_mut().server.is_none());
    assert!(runner.app_mut().account.is_none());
}

/// review finding 5081309925: the change is saved before anything is
/// removed, so a restart part way through finds the server still asked
/// for; the old server's books go once the next address is chosen, and
/// only then is it kept. Disarm check (run once, went red): with the
/// downloads forgotten as the change starts, as before, the book was
/// removed before the change was saved.
#[test]
fn change_server_removes_the_downloaded_books_once_the_change_is_saved() {
    if BUILD_SERVER.is_some() {
        return;
    }
    let (mut runner, _) = home();
    let _ = runner.store_result(StoreResult::Loaded {
        key: books::KEY.to_owned(),
        value: Some(one_book()),
    });
    let _ = runner.action(action_id("home-menu"));
    let _ = runner.action(action_id("change-server"));
    let commands = runner.action(action_id("server-change"));
    assert!(
        !removed(&commands, "bk1.epub"),
        "nothing goes before the change is saved"
    );
    let key = sync::record_key("bk1").expect("a record key");
    assert!(!forgot(&commands, &key));
    let commands = answer_stores(&mut runner, commands, None);
    assert!(!removed(&commands, "bk1.epub"));
    let screen = last_screen(&commands).expect("the address screen");
    assert!(screen_text(&screen).contains("Your Pharos server address"));

    let _ = runner.action(action_id(TYPE_SERVER));
    let commands = type_into(&mut runner, "https://next.example");
    let commands = answer_directly(&mut runner, commands, None, Some(&one_book()));
    assert!(removed(&commands, "bk1.epub"), "the book goes");
    assert!(forgot(&commands, &key), "the book's sync record goes");
    let index = save_at(&commands, books::KEY).expect("index saved");
    let server = save_at(&commands, SERVER_KEY).expect("address saved");
    assert!(index < server);
    assert!(asked(&commands, "https://next.example/QuickConnect/Initiate").is_some());
}

/// review finding 5079671834: a sign-in that cannot reach the typed server
/// offers to change the address, and changing it stops the sign-in's
/// requests. Disarm check (run once, went red): with the Problem screen
/// offering only Try again, no Change server showed.
#[test]
fn a_failed_sign_in_offers_to_change_the_address() {
    let (mut runner, commands) = started(None);
    let (initiate, _) = asked(&commands, "/QuickConnect/Initiate").expect("initiate");
    let commands = runner.task_outcome(initiate, TaskOutcome::Failed(TaskError::Offline));
    let screen = last_screen(&commands).expect("a problem screen");
    assert!(
        screen_text(&screen).contains("Change server"),
        "{}",
        screen_text(&screen)
    );
    assert!(screen.validate(&CLARA_BW_METRICS).is_empty());
    let commands = runner.action(action_id(EDIT_SERVER));
    let screen = last_screen(&commands).expect("the confirm screen");
    assert!(screen_text(&screen).contains("Keep it"));
    // The change is saved, then the address is asked for.
    let commands = runner.action(action_id("server-change"));
    let commands = answer_stores(&mut runner, commands, None);
    let screen = last_screen(&commands).expect("the address screen");
    assert!(screen_text(&screen).contains("Your Pharos server address"));
    assert!(spawns(&commands).is_empty(), "nothing more is asked of it");
}

/// review finding 5079671834 (review 2): the sign-in screens offer Change
/// server too, so a wrong server that still hands out codes can be left.
/// Disarm check (run once, went red): without the button, the code screen
/// showed none.
#[test]
fn the_sign_in_screens_offer_to_change_the_address() {
    let (mut runner, commands) = started(None);
    let screen = last_screen(&commands).expect("the sign-in screen");
    assert!(screen_text(&screen).contains("Change server"));
    let (initiate, _) = asked(&commands, "/QuickConnect/Initiate").expect("initiate");
    let commands = runner.task_outcome(initiate, ok(r#"{"Code":"123456","Secret":"s3cr3t"}"#));
    let screen = last_screen(&commands).expect("the code screen");
    assert!(
        screen_text(&screen).contains("123456"),
        "{}",
        screen_text(&screen)
    );
    assert!(screen_text(&screen).contains("Change server"));
    assert!(screen.validate(&CLARA_BW_METRICS).is_empty());
    // The sign-in's wait stops as the question opens, so a code arriving
    // while it shows cannot leave it (review finding 5081309928). Disarm
    // check (run once, went red): without the cancel, the wait was held.
    let waiting = slept(&commands).expect("the code's wait");
    let commands = runner.action(action_id(EDIT_SERVER));
    assert!(screen_text(&last_screen(&commands).expect("confirm")).contains("Keep it"));
    assert!(
        commands
            .iter()
            .any(|command| matches!(command, Command::Cancel(task) if *task == waiting)),
        "the wait is cancelled"
    );
    assert!(runner
        .app_mut()
        .tasks
        .iter()
        .all(|(_, work)| matches!(work, Work::DrawWait)));
    let commands = runner.task_outcome(waiting, TaskOutcome::Completed(Vec::new()));
    assert!(spawns(&commands).is_empty(), "nothing more is asked");
    assert!(matches!(runner.app_mut().view, View::ConfirmServer));
}

/// review finding 5080808572: a change the store refuses does not reach the
/// address screen; it says so and keeps the reader where it was.
/// Disarm check (run once, went red): with the address screen shown as the
/// change was sent, as before, the refused change showed it.
#[test]
fn a_change_the_store_refuses_says_so() {
    let (mut runner, _) = home();
    let _ = runner.store_result(StoreResult::Loaded {
        key: books::KEY.to_owned(),
        value: None,
    });
    let _ = runner.action(action_id("home-menu"));
    let _ = runner.action(action_id("change-server"));
    let commands = runner.action(action_id("server-change"));
    let commands = answer_stores(&mut runner, commands, Some(SERVER_KEY));
    let screen = last_screen(&commands).expect("a problem screen");
    let text = screen_text(&screen);
    assert!(text.contains("The server was not changed"), "{text}");
    assert!(!text.contains("Your Pharos server address"));
    assert!(runner.app_mut().changing.is_none());
}

/// Signed in, the problem screen keeps to Try again: changing server then
/// goes through the home menu, which signs out first.
#[test]
fn a_problem_while_signed_in_does_not_offer_the_address() {
    let (mut runner, commands) = started(Some(&account()));
    let (views, _) = asked(&commands, "/Users/u1/Views").expect("views");
    let commands = runner.task_outcome(views, TaskOutcome::Failed(TaskError::Offline));
    let screen = last_screen(&commands).expect("a problem screen");
    assert!(!screen_text(&screen).contains("Change server"));
}

/// review finding 5079671841: Change server stops every request on its way to
/// the old server, so no late reply acts for it. Disarm check (run once,
/// went red): without `cancel_server_work`, the home screen's requests
/// were still held.
#[test]
fn change_server_stops_the_old_servers_requests() {
    let (mut runner, _) = home();
    // The libraries asked for again: a request on its way.
    let asked_again = runner.action(action_id("retry"));
    assert!(asked(&asked_again, "/Users/u1/Views").is_some());
    let _ = runner.action(action_id("home-menu"));
    let _ = runner.action(action_id("change-server"));
    let held_before = runner.app_mut().tasks.len();
    assert!(held_before > 0, "a request is on its way");
    let commands = runner.action(action_id("server-change"));
    let cancelled = commands
        .iter()
        .filter(|command| matches!(command, Command::Cancel(_)))
        .count();
    assert!(
        runner
            .app_mut()
            .tasks
            .iter()
            .all(|(_, work)| matches!(work, Work::DrawWait)),
        "only the draw wait stays"
    );
    assert!(cancelled > 0, "held {held_before}, cancelled {cancelled}");
}

/// review finding 5079671841 (review 2): the last play report still goes
/// after a change, but its answer is not looked at, so an old server's 401
/// cannot sign out the account signed in after it. Disarm check (run once,
/// went red): with the report kept in `tasks`, as before, the 401 signed
/// the new account out.
/// The report Change server itself sends, as it stops playback, is
/// detached too (review 3 of 5079671841): playback stops before the old
/// server's work does. Disarm check (run once, went red): with playback
/// stopped after the work was cancelled, as before, the report was held
/// and its 401 signed the next account out.
#[test]
fn an_old_servers_report_cannot_sign_out_the_next_account() {
    let (mut runner, _) = playing();
    let _ = runner.action(ActionId::BACK);
    let _ = runner.action(ActionId::BACK);
    let _ = runner.action(ActionId::BACK);
    let _ = runner.action(action_id("home-menu"));
    let _ = runner.action(action_id("change-server"));
    let commands = runner.action(action_id("server-change"));
    let (report, _) = asked(&commands, "/Sessions/Playing/Stopped").expect("the last report");
    assert!(
        !commands
            .iter()
            .any(|command| matches!(command, Command::Cancel(task) if *task == report)),
        "the report is not cancelled"
    );
    assert!(
        !runner
            .app_mut()
            .tasks
            .iter()
            .any(|(task, _)| *task == report),
        "its answer is not looked at"
    );
    let _ = answer_stores(&mut runner, commands, None);
    // Signed in to the next server.
    runner.app_mut().account = Some(account());
    let _ = runner.task_outcome(report, TaskOutcome::Failed(TaskError::Unauthorized));
    assert!(runner.app_mut().account.is_some(), "still signed in");
}

/// review finding 5082269691: the libraries failing while Change server is
/// asked leave the question showing, and Keep it asks for them again.
/// Disarm check (run once, went red): without the fence, the failure
/// replaced the question with the problem screen.
#[test]
fn a_late_library_failure_leaves_the_change_question() {
    let (mut runner, _) = home();
    let asked_again = runner.action(action_id("retry"));
    let (views, _) = asked(&asked_again, "/Users/u1/Views").expect("views");
    let _ = runner.action(action_id("home-menu"));
    let _ = runner.action(action_id("change-server"));
    let commands = runner.task_outcome(views, TaskOutcome::Failed(TaskError::Offline));
    assert!(matches!(runner.app_mut().view, View::ConfirmServer));
    assert!(
        last_screen(&commands).is_none_or(|s| screen_text(&s).contains("Keep it")),
        "the question stays"
    );
    let commands = runner.action(action_id("server-keep"));
    assert!(
        asked(&commands, "/Users/u1/Views").is_some(),
        "Keep it asks for the libraries again"
    );
}

/// A sign-in the runtime has no room for says so, with Try again, rather
/// than waiting for a code nothing asked for (review body finding).
/// Disarm check (run once, went red): without the check, the code screen
/// waited with no request on its way.
#[test]
fn a_sign_in_with_no_room_says_so() {
    let (mut runner, _) = started(None);
    let mut context = runner.context();
    while context.spawn(Task::Sleep { seconds: 60 }).is_some() {}
    runner.app_mut().sign_in(&mut context);
    let view = &runner.app_mut().view;
    assert!(
        matches!(view, View::Problem(why) if why.contains("busy")),
        "{view:?}"
    );
}
