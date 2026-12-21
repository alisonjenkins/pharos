//! Page-wide state written as `data-*` on `<html>`, for the CSS that would
//! otherwise ask the page with `:has()`. The TV's WebView has no `:has()`
//! and drops every rule that uses it (spec 051 FR-601, B1578).

use std::cell::RefCell;
use std::collections::HashMap;

use dioxus::prelude::*;

use super::platform;

/// The stage's view on `<html>`: `full`, `floating` or `mini`, absent when
/// nothing is docked.
pub const STAGE: &str = "data-stage";
/// The mini bar counts down to the next video.
pub const STAGE_NEXT: &str = "data-stage-next";
/// A player shows that the connection is lost, so the shell need not.
pub const PLAYER_LOST: &str = "data-player-lost";
/// The A to Z rail is on the page.
pub const LETTERS: &str = "data-letters";
/// The rail is of years, which is wider.
pub const YEARS: &str = "data-years";
/// The seek bar shows its preview.
pub const SEEK_PREVIEW: &str = "data-seek-preview";
/// The reader is open.
pub const READER: &str = "data-reader";

/// How many mounted components hold each flag; it is on while any does, so
/// two players or two rails mounting and unmounting out of order leave it
/// right.
#[derive(Debug, Default)]
pub struct Holders(HashMap<&'static str, u32>);

impl Holders {
    /// One more holder; true when the flag turns on.
    pub fn hold(&mut self, name: &'static str) -> bool {
        let n = self.0.entry(name).or_default();
        *n += 1;
        *n == 1
    }

    /// One holder fewer; true when the flag turns off.
    pub fn release(&mut self, name: &'static str) -> bool {
        match self.0.get_mut(name) {
            Some(n) if *n > 1 => {
                *n -= 1;
                false
            }
            Some(_) => {
                self.0.remove(name);
                true
            }
            None => false,
        }
    }
}

/// The values last written, so an unchanged one is neither written nor
/// logged again.
#[derive(Debug, Default)]
pub struct Written(HashMap<&'static str, Option<String>>);

impl Written {
    /// Whether `value` differs from what `name` holds now; records it.
    pub fn changes(&mut self, name: &'static str, value: Option<&str>) -> bool {
        let old = self.0.insert(name, value.map(str::to_owned));
        old.flatten().as_deref() != value
    }
}

thread_local! {
    static HOLDERS: RefCell<Holders> = RefCell::new(Holders::default());
    static WRITTEN: RefCell<Written> = RefCell::new(Written::default());
}

/// The log line for a change of `name` to `value`.
pub fn line(name: &str, value: Option<&str>) -> String {
    format!(
        "pharos: root data name={name} value={}",
        value.unwrap_or("none")
    )
}

/// Write `name` on `<html>` as `value`, or remove it, logging a change.
pub fn set(name: &'static str, value: Option<&str>) {
    if !WRITTEN.with(|w| w.borrow_mut().changes(name, value)) {
        return;
    }
    platform::info(&line(name, value));
    platform::set_root_data(name, value);
}

/// Holds `name` on `<html>` while the calling component is mounted.
pub fn use_root_flag(name: &'static str) {
    use_hook(move || {
        if HOLDERS.with(|h| h.borrow_mut().hold(name)) {
            set(name, Some(""));
        }
    });
    use_drop(move || {
        if HOLDERS.with(|h| h.borrow_mut().release(name)) {
            set(name, None);
        }
    });
}

/// A component that holds `name` while it is rendered, for a flag that goes
/// with an element shown under a condition.
#[component]
pub fn RootFlag(name: &'static str) -> Element {
    use_root_flag(name);
    rsx! {}
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `:has()` rules in `sheet` that no `has-allowed:` note in the
    /// rule's own leading comment lets through, by line.
    fn unallowed_has(sheet: &str) -> Vec<usize> {
        sheet
            .match_indices(":has(")
            .map(|(at, _)| at)
            .filter(|&at| {
                let before = &sheet[..at];
                let in_comment = before.rfind("/*") > before.rfind("*/");
                let rule_start = before.rfind('}').map_or(0, |i| i + 1);
                !in_comment && !before[rule_start..].contains("has-allowed:")
            })
            .map(|at| sheet[..at].lines().count())
            .collect()
    }

    /// FR-602 / V1591: the TV's WebView drops any rule with `:has()`, so a
    /// new one ships only with a `has-allowed:` note saying why the TV
    /// can go without it.
    #[test]
    fn no_rule_leans_on_has_unless_the_tv_can_go_without_it() {
        let sheet = include_str!("../../assets/pharos.css");
        assert_eq!(
            unallowed_has(sheet),
            Vec::<usize>::new(),
            "lines of pharos.css"
        );
    }

    #[test]
    fn the_has_check_sees_a_rule_and_skips_comments_and_allowed_ones() {
        let sheet = "a { x: 1; }\n/* no :has() here */\nb:has(c) { y: 2; }\n\
                     /* has-allowed: why */\nd:has(e) { z: 3; }\n";
        assert_eq!(unallowed_has(sheet), vec![3]);
    }

    #[test]
    fn a_flag_stays_on_until_its_last_holder_goes() {
        let mut h = Holders::default();
        assert!(h.hold(LETTERS));
        assert!(!h.hold(LETTERS));
        assert!(!h.release(LETTERS));
        assert!(h.release(LETTERS));
        assert!(
            !h.release(LETTERS),
            "a release with no holder changes nothing"
        );
        assert!(h.hold(LETTERS));
    }

    #[test]
    fn flags_are_held_apart() {
        let mut h = Holders::default();
        assert!(h.hold(LETTERS));
        assert!(h.hold(YEARS));
        assert!(h.release(YEARS));
        assert!(!h.hold(LETTERS));
    }

    #[test]
    fn only_a_change_is_written() {
        let mut w = Written::default();
        assert!(!w.changes(STAGE, None), "absent is the start");
        assert!(w.changes(STAGE, Some("mini")));
        assert!(!w.changes(STAGE, Some("mini")));
        assert!(w.changes(STAGE, Some("full")));
        assert!(w.changes(STAGE, None));
    }

    #[test]
    fn the_line_names_the_flag_and_its_value() {
        assert_eq!(
            line(STAGE, Some("mini")),
            "pharos: root data name=data-stage value=mini"
        );
        assert_eq!(
            line(READER, None),
            "pharos: root data name=data-reader value=none"
        );
    }
}
