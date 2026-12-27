//! A watch link with a start time (spec 051 FR-107): `/ui/watch/{id}?t=754`
//! opens the player at 12:34. The pure parts are here: reading `t`, building
//! the link, and the hold that keeps a link's start from overwriting the
//! saved position until playback has run for the minimum resume point.

use std::cell::Cell;

use pharos_client::api::ItemRef;

use super::route::Route;

/// The server's default minimum resume point (ADR-0114): a position
/// earlier than this is not saved. The client does not know the configured
/// value, so it holds reports at least this long, or 2 % of the runtime.
pub const MIN_RESUME_MS: u64 = 60_000;
const MIN_RESUME_PERCENT: u64 = 2;

/// The start time a watch URL's query carries, in milliseconds: `?t=` whole
/// seconds, digits only, capped at the runtime (when known). `None` when
/// absent or malformed. An explicit `?t=0` is `Some(0)`: the link asks for
/// the start, over the recipient's saved place.
pub fn start_from_query(search: &str, runtime_ms: u64) -> Option<u64> {
    let query = search.strip_prefix('?').unwrap_or(search);
    let query = query.split('#').next().unwrap_or_default();
    let value = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("t="))
        .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))?;
    // Longer than any runtime in seconds: saturate rather than overflow.
    let secs = value.parse::<u64>().unwrap_or(u64::MAX);
    let ms = secs.saturating_mul(1000);
    let ms = if runtime_ms > 0 {
        ms.min(runtime_ms)
    } else {
        ms
    };
    Some(ms)
}

/// The link to watch `id` from `position_ms` (whole seconds, rounded down).
/// Always timed, `?t=0` under a second in: the link opens where it was
/// copied, not at the recipient's saved place.
pub fn link(origin: &str, id: ItemRef, position_ms: u64) -> String {
    format!(
        "{origin}{}?t={}",
        Route::Watch(id).path(),
        position_ms / 1000
    )
}

/// The title page's link: where the title is, no time.
pub fn title_link(origin: &str, id: ItemRef) -> String {
    format!("{origin}{}", Route::Title(id).path())
}

/// The position until which a link opened at `start_ms` sends no progress:
/// `max(60 s, 2 % of the runtime)` past the start.
pub fn hold_until_ms(start_ms: u64, runtime_ms: u64) -> u64 {
    let minimum = MIN_RESUME_MS.max(runtime_ms / 100 * MIN_RESUME_PERCENT);
    start_ms.saturating_add(minimum)
}

/// What a link's start does to progress reports.
#[derive(Debug)]
pub struct LinkHold {
    pub start_ms: u64,
    pub until_ms: u64,
    released: Cell<bool>,
}

/// Where a hold stands at a position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldState {
    Holding,
    /// The position just reached the end of the hold.
    Released,
    /// Released earlier.
    Open,
}

impl LinkHold {
    pub fn new(start_ms: u64, runtime_ms: u64) -> Self {
        Self {
            start_ms,
            until_ms: hold_until_ms(start_ms, runtime_ms),
            released: Cell::new(false),
        }
    }

    /// Checks the position; once released it stays released, so seeking
    /// back does not hold again.
    pub fn check(&self, position_ms: u64) -> HoldState {
        if self.released.get() {
            HoldState::Open
        } else if position_ms >= self.until_ms {
            self.released.set(true);
            HoldState::Released
        } else {
            HoldState::Holding
        }
    }

    /// The media played to its end: a real finish, so the hold lets the
    /// stop through and the server judges it by its own played threshold
    /// (which the client does not know), as it would any playback that
    /// reached the end. A hold that runs past the runtime (a link opened
    /// near the end) would otherwise keep the item from being marked
    /// watched. Answers whether this released it.
    pub fn finish(&self) -> bool {
        !self.released.replace(true)
    }

    /// Whether reports are held at `position_ms`.
    pub fn holds(&self, position_ms: u64) -> bool {
        self.check(position_ms) == HoldState::Holding
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> ItemRef {
        ItemRef::Real(42)
    }

    #[test]
    fn t_is_whole_seconds_in_milliseconds() {
        assert_eq!(start_from_query("?t=754", 0), Some(754_000));
        assert_eq!(start_from_query("t=754", 0), Some(754_000));
        assert_eq!(start_from_query("?a=1&t=90&b=2", 0), Some(90_000));
        assert_eq!(start_from_query("?t=90#x", 0), Some(90_000));
    }

    #[test]
    fn t_must_be_digits_only() {
        for bad in [
            "", "?", "?t=", "?t=1.5", "?t=-5", "?t=1m30s", "?t=+5", "?T=5", "?start=5",
        ] {
            assert_eq!(start_from_query(bad, 0), None, "{bad}");
        }
    }

    #[test]
    fn an_explicit_zero_asks_for_the_start() {
        assert_eq!(start_from_query("?t=0", 600_000), Some(0));
        assert_eq!(start_from_query("?t=0000", 0), Some(0));
    }

    #[test]
    fn t_is_capped_at_the_runtime() {
        assert_eq!(start_from_query("?t=99999", 600_000), Some(600_000));
        assert_eq!(start_from_query("?t=599", 600_000), Some(599_000));
        assert_eq!(
            start_from_query("?t=99999999999999999999999", 600_000),
            Some(600_000)
        );
        assert!(start_from_query("?t=99999999999999999999999", 0).is_some());
    }

    #[test]
    fn a_link_names_the_watch_page_and_whole_seconds() {
        assert_eq!(
            link("https://pharos.example", id(), 754_900),
            "https://pharos.example/ui/watch/42?t=754"
        );
        assert_eq!(
            link("https://pharos.example", id(), 900),
            "https://pharos.example/ui/watch/42?t=0",
            "a link copied at 00:00 still opens at the start"
        );
        assert_eq!(
            start_from_query(&link("", id(), 900).replace("/ui/watch/42", ""), 0),
            Some(0)
        );
        let url = link("https://pharos.example", id(), 61_000);
        assert_eq!(
            start_from_query(url.split_once('?').map_or("", |(_, q)| q), 0),
            Some(61_000)
        );
        assert_eq!(
            title_link("https://pharos.example", id()),
            "https://pharos.example/ui/title/42"
        );
    }

    #[test]
    fn the_hold_is_sixty_seconds_or_two_percent_of_the_runtime() {
        // A 20-minute episode: 2 % is 24 s, so the 60 s floor rules.
        assert_eq!(hold_until_ms(300_000, 1_200_000), 360_000);
        // A 3-hour film: 2 % is 216 s.
        assert_eq!(hold_until_ms(300_000, 10_800_000), 516_000);
        assert_eq!(hold_until_ms(u64::MAX, 10_800_000), u64::MAX);
    }

    #[test]
    fn reports_stay_held_until_playback_runs_past_the_minimum() {
        let hold = LinkHold::new(300_000, 1_200_000);
        assert!(hold.holds(300_000));
        assert!(hold.holds(359_999));
        assert_eq!(hold.check(360_000), HoldState::Released);
        assert!(!hold.holds(360_001));
        // A seek back does not hold again.
        assert!(!hold.holds(10_000));
        assert_eq!(hold.check(10_000), HoldState::Open);
    }

    #[test]
    fn a_hold_past_the_end_never_holds_the_stop_that_marks_it_watched() {
        // A 20-minute episode opened 30 s from its end: the hold would run
        // past the runtime, so the stop at the end must still go through.
        let hold = LinkHold::new(1_170_000, 1_200_000);
        assert!(hold.until_ms > 1_200_000);
        // CR #1620: no position short of a real finish is waived, whatever
        // the server's played threshold. At 100 %, closing at 1 196 s of a
        // link to 1 195 s is unfinished and must store nothing.
        let at_100 = LinkHold::new(1_195_000, 1_200_000);
        assert!(at_100.holds(1_196_000));
        assert!(at_100.holds(1_199_999));
        assert!(hold.holds(1_195_000));
        // Played to the end: released, so the stop goes through and the
        // server marks it watched by its own threshold. Once only.
        assert!(hold.finish());
        assert!(!hold.finish());
        assert!(!hold.holds(1_200_000));
        assert_eq!(hold.check(1_200_000), HoldState::Open);
    }

    #[test]
    fn a_watch_path_with_a_trailing_slash_is_the_same_page() {
        // `linked_start` compares parsed routes, so the start applies to
        // any spelling of the item's watch page and to no other item's.
        for path in ["/ui/watch/42", "/ui/watch/42/", "/UI/Watch/42"] {
            assert_eq!(Route::parse(path), Route::Watch(id()), "{path}");
        }
        assert_ne!(Route::parse("/ui/watch/43"), Route::Watch(id()));
    }
}
