//! Where the keyboard focus goes when the page changes, and what a screen
//! reader is told (spec 051 FR-704). A page change leaves the focus on the
//! link that was pressed, or on nothing once that link is gone, so a
//! keyboard or screen-reader user starts again from the top of the frame
//! and hears nothing about the new page. The new page's heading takes the
//! focus instead, and a live line names the page.
//!
//! The decision is here, pure; the platform does the move and says what it
//! found (`heading`, `main`, `kept_in_page` or `none`).

use super::route::Route;

/// Whether a page change should move the focus, and if not, why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Move it to the new page's heading (or the page itself).
    Move,
    /// Leave it, for the reason named.
    Leave(&'static str),
}

impl Decision {
    pub fn label(self) -> &'static str {
        match self {
            Decision::Move => "move",
            Decision::Leave(_) => "leave",
        }
    }

    pub fn reason(self) -> &'static str {
        match self {
            Decision::Move => "page_changed",
            Decision::Leave(reason) => reason,
        }
    }
}

/// What to do with the focus after the page changed to `to`.
/// `remote_driven`: the TV, whose D-pad focus each page places itself.
pub fn on_page_change(to: &Route, remote_driven: bool) -> Decision {
    if remote_driven {
        return Decision::Leave("remote");
    }
    match to {
        // The player and the reader place their own focus on their controls.
        Route::Watch(_) => Decision::Leave("player"),
        Route::Read(_) => Decision::Leave("reader"),
        // The page it moved to is the change that counts.
        Route::Moved { .. } => Decision::Leave("moved"),
        // The sign-in page focuses its name field (B827).
        Route::SignIn => Decision::Leave("signin"),
        _ => Decision::Move,
    }
}

/// Whether a page's own arrival target (a title page's Play, spec 029) may
/// take the focus: yes when the focus is outside `main`, or still where the
/// page change put it (the heading, or `main` while the page loads); no when
/// the visitor or the page has put it on something else in `main` (V1596,
/// B1584). The arrival target is the better start, so it wins over the
/// heading the page change chose.
pub fn arrival_may_take(focus_in_main: bool, focus_from_page_change: bool) -> bool {
    !focus_in_main || focus_from_page_change
}

/// A section's own menu that stays mounted from one of its pages to the
/// next (Settings' sidebar). A link activated by keyboard there keeps the
/// focus across the page change; that focus was the visitor's on the last
/// page, not one the new page placed.
pub const PAGE_NAV_ATTR: &str = "data-page-nav";

/// Focus that survived from before the page change: inside the kept last
/// listing (`RETAINED`) or a section menu that stays mounted
/// (`PAGE_NAV_ATTR`). Such focus does not count as the new page's.
pub const SURVIVED: &str = "[aria-busy=\"true\"], [data-page-nav]";

/// Whether the new page already holds the focus, so the page change leaves
/// it be: the focus is inside `main` (not `main` itself) and not focus that
/// survived from the last page (`SURVIVED`). A tile activated by keyboard
/// in the kept listing keeps the focus until the listing is replaced, and a
/// Settings sidebar link keeps it while the panel beside it changes; the
/// page change must still move it to the new page's heading.
pub fn page_holds_focus(focus_in_main: bool, focus_in_retained: bool) -> bool {
    focus_in_main && !focus_in_retained
}

/// Whether a page change is named in the live line: not the first page, and
/// never while signed out, when the sign-in form shows over any route.
pub fn may_announce(visit: u32, signed_out: bool) -> bool {
    visit > 0 && !signed_out
}

/// What the live line says after a page change: the page's name, or `None`
/// while an item's name has not loaded (it is said once it has).
pub fn spoken(to: &Route, name: Option<&str>) -> Option<String> {
    match to {
        Route::Home => Some("Home".to_owned()),
        Route::Moved { .. } => None,
        _ => to.page_name(name).map(str::to_owned),
    }
}

/// The skip link's text and the id it jumps to (FR-704).
pub const SKIP_LINK: &str = "Skip to content";
/// The id of the live line that names a page after a page change.
pub const ANNOUNCER_ID: &str = "pharos-page-announcer";
/// The last page's content, kept up dimmed while the next one loads
/// (`views::Busy`, B822). Its heading is not the new page's start, so the
/// page-change focus waits until it is replaced.
pub const RETAINED: &str = "[aria-busy=\"true\"]";

#[cfg(test)]
mod tests {
    use super::*;
    use pharos_client::api::ItemRef;

    /// V1596: a page change moves the focus on a keyboard or touch shell,
    /// never on the TV, and never into a player or reader that places its own.
    #[test]
    fn a_page_change_moves_the_focus_except_where_the_page_places_it() {
        assert_eq!(on_page_change(&Route::Downloads, false), Decision::Move);
        assert_eq!(
            on_page_change(&Route::Title(ItemRef::Real(1)), false),
            Decision::Move
        );
        assert_eq!(on_page_change(&Route::Home, false), Decision::Move);
        assert_eq!(
            on_page_change(&Route::Home, true),
            Decision::Leave("remote")
        );
        assert_eq!(
            on_page_change(&Route::Watch(ItemRef::Real(1)), false),
            Decision::Leave("player")
        );
        assert_eq!(
            on_page_change(&Route::Read(ItemRef::Real(1)), false),
            Decision::Leave("reader")
        );
        assert_eq!(
            on_page_change(&Route::SignIn, false),
            Decision::Leave("signin")
        );
        assert_eq!(
            on_page_change(&Route::parse("/ui/downloads"), false),
            Decision::Leave("moved")
        );
    }

    /// V1596 with spec 029: the title page focuses Play once it loads,
    /// after the page change put the focus on `main` (or the heading); Play
    /// wins. Focus the visitor put in the page stays where it is.
    /// FR-704: a page of the last session (Account, after Sign out) is
    /// never named over the sign-in form; the first page is not named.
    #[test]
    fn nothing_is_announced_while_signed_out() {
        assert!(!may_announce(3, true));
        assert!(!may_announce(0, false));
        assert!(may_announce(3, false));
    }

    /// The survived-focus selector covers both the kept listing and the
    /// section menus, so neither is read as the new page's focus.
    #[test]
    fn focus_survived_from_the_last_page_covers_the_kept_listing_and_menus() {
        assert!(SURVIVED.contains(RETAINED), "{SURVIVED}");
        assert!(
            SURVIVED.contains(&format!("[{PAGE_NAV_ATTR}]")),
            "{SURVIVED}"
        );
    }

    /// B1584: a keyboard-activated tile in the kept busy listing is the last
    /// page's focus, so the page change still moves it (delayed load).
    #[test]
    fn a_tile_focused_in_the_kept_listing_does_not_keep_the_focus() {
        // Opened by keyboard, the next page still loading: the tile is in
        // `main` but in the kept listing.
        assert!(!page_holds_focus(true, true));
        // The new page put the focus on its own control.
        assert!(page_holds_focus(true, false));
        // Focus outside `main` (the top bar).
        assert!(!page_holds_focus(false, false));
    }

    #[test]
    fn the_page_focuses_its_main_action_after_the_heading_loaded() {
        // The page change put it on the heading or main: Play takes it.
        assert!(arrival_may_take(true, true));
        // Nothing in the page has it yet: Play takes it.
        assert!(arrival_may_take(false, false));
        // The visitor (or the page) chose something in main: it stays.
        assert!(!arrival_may_take(true, false));
    }

    #[test]
    fn decision_labels_and_reasons_are_stable() {
        assert_eq!(Decision::Move.label(), "move");
        assert_eq!(Decision::Move.reason(), "page_changed");
        assert_eq!(Decision::Leave("remote").label(), "leave");
        assert_eq!(Decision::Leave("remote").reason(), "remote");
    }

    #[test]
    fn the_live_line_names_the_page() {
        assert_eq!(spoken(&Route::Home, None).as_deref(), Some("Home"));
        assert_eq!(
            spoken(&Route::Downloads, None).as_deref(),
            Some("Downloads")
        );
        let title = Route::Title(ItemRef::Real(3));
        assert_eq!(spoken(&title, None), None, "said once the name loads");
        assert_eq!(spoken(&title, Some("Film AX")).as_deref(), Some("Film AX"));
        assert_eq!(spoken(&Route::parse("/ui/downloads"), None), None);
    }
}
