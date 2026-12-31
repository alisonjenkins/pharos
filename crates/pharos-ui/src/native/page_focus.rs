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
