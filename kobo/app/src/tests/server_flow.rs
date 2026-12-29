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
    assert_eq!(
        saved(&commands, SERVER_KEY),
        Some(b"https://Pharos.Example".to_vec())
    );
    assert!(asked(&commands, "https://Pharos.Example/QuickConnect/Initiate").is_some());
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

    let _ = runner.action(action_id("home-menu"));
    let _ = runner.action(action_id("change-server"));
    let commands = runner.action(action_id("server-change"));
    assert!(forgot(&commands, ACCOUNT_KEY));
    assert!(forgot(&commands, SERVER_KEY));
    assert!(forgot(&commands, books::KEY));
    let screen = last_screen(&commands).expect("the address screen");
    assert!(screen_text(&screen).contains("Your Pharos server address"));
    assert!(screen.validate(&CLARA_BW_METRICS).is_empty());
    assert!(runner.app_mut().server.is_none());
    assert!(runner.app_mut().account.is_none());
}

#[test]
fn change_server_removes_the_downloaded_books() {
    let (mut runner, _) = home();
    let record = books::Shelf {
        saved: vec![books::Saved {
            id: "bk1".to_owned(),
            file: "bk1.epub".to_owned(),
            size: 10,
            memory: String::new(),
        }],
    };
    let _ = runner.store_result(StoreResult::Loaded {
        key: books::KEY.to_owned(),
        value: Some(record.encode()),
    });
    let _ = runner.action(action_id("home-menu"));
    let _ = runner.action(action_id("change-server"));
    let commands = runner.action(action_id("server-change"));
    assert!(commands.iter().any(|command| matches!(
        command,
        Command::Store(StoreRequest::ShelfRemove { name }) if name == "bk1.epub"
    )));
}
