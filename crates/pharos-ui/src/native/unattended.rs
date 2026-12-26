//! Playback with nobody watching (spec 051 G2, ADR 0168): whether Up next
//! plays the next episode by itself, the "Still watching?" question, and
//! the sleep timer for video and music.
//!
//! The rules are pure functions here so host tests cover them; the player in
//! `app.rs` applies them, and `watch_view` / `listen` draw them.

use dioxus::prelude::*;
use pharos_client::api::{ClientEvent, ClientEventKind, ClientLevel, ItemRef};

use super::platform;

/// The account pref behind Settings → Playback → "Play the next episode by
/// itself" (FR-201). The server keeps it as the Jellyfin configuration's
/// `EnableNextEpisodeAutoPlay`, which the old preferences pane writes too.
pub const NEXT_EPISODE_PREF: &str = "playback.next_episode_auto_play";

/// Automatic moves to the next episode in a row, with no input from the
/// viewer, after which the next Up next asks "Still watching?" instead of
/// playing on (FR-202, ADR 0168).
pub const STILL_WATCHING_AFTER: u32 = 3;

/// How long "Still watching?" waits, from the moment Up next would have
/// played on, before the player stops as the Stop key does (FR-203).
pub const STILL_WATCHING_WAIT_MS: u32 = 60_000;

/// The stored pref as a switch: unset or anything but `false` is on, the
/// default (FR-201).
pub fn plays_next_by_itself(stored: &str) -> bool {
    stored.trim() != "false"
}

/// The pref's stored value for the switch.
pub fn next_episode_value(on: bool) -> &'static str {
    if on {
        "true"
    } else {
        "false"
    }
}

/// The account's "Play the next episode by itself", as the app last read
/// or set it; `None` until it has been read. Provided by the app root, so
/// each episode's player reads it without a call of its own.
#[derive(Clone, Copy)]
pub struct NextEpisodeAuto(pub Signal<Option<bool>>);

impl NextEpisodeAuto {
    /// The switch, on while it has not been read.
    pub fn on(self) -> bool {
        self.0.peek().unwrap_or(true)
    }
}

/// Who wants the screen kept on (051 FR-206), by view: gapless playback
/// mounts the next song's view, paused, beside the playing one, so one
/// view letting go must not release another's want. The screen stays on
/// while any view wants it.
#[derive(Debug, Default)]
pub struct WakeWants {
    wants: std::collections::BTreeMap<u64, &'static str>,
    next_id: u64,
}

impl WakeWants {
    /// A new view's id.
    pub fn join(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// `id` wants the screen on for `reason`, or no longer (`None`).
    /// Returns the platform's new want when it changed: `Some(None)` to
    /// release, `Some(Some(r))` to hold, `None` when nothing changes.
    pub fn set(&mut self, id: u64, reason: Option<&'static str>) -> Option<Option<&'static str>> {
        let before = self.effective();
        match reason {
            Some(r) => {
                self.wants.insert(id, r);
            }
            None => {
                self.wants.remove(&id);
            }
        }
        let after = self.effective();
        (before != after).then_some(after)
    }

    fn effective(&self) -> Option<&'static str> {
        self.wants.values().next().copied()
    }
}

thread_local! {
    static WAKE_WANTS: std::cell::RefCell<WakeWants> = std::cell::RefCell::default();
}

/// This view's want of the screen kept on, `None` when it lets go; the
/// platform hears only a change in what all the views want together.
pub fn want_screen_on(id: u64, reason: Option<&'static str>) {
    if let Some(want) = WAKE_WANTS.with(|w| w.borrow_mut().set(id, reason)) {
        platform::keep_screen_on(want);
    }
}

/// A view's id for [`want_screen_on`].
pub fn screen_wake_id() -> u64 {
    WAKE_WANTS.with(|w| w.borrow_mut().join())
}

/// How long a cut-off fade's stop waits for the next player: the episode
/// Up next plays on to starts within this, and a play the viewer starts
/// much later is theirs, not the timer's.
pub const STOP_OWED_FOR_MS: f64 = 60_000.0;

thread_local! {
    static STOP_OWED: std::cell::Cell<Option<f64>> = const { std::cell::Cell::new(None) };
}

/// A fired sleep timer's fade was cut off before its pause (the player was
/// replaced, as Up next playing on mid-fade does): the next player to play
/// stops instead (051 FR-204).
pub fn owe_stop() {
    STOP_OWED.with(|o| o.set(Some(platform::now_ms())));
    platform::info("pharos: sleep timer stop owed reason=fade_cut_off");
}

/// Whether a stop is owed, clearing it: the player that takes it stops.
/// Timed on the monotonic clock, so a wall-clock jump neither drops nor
/// stretches it.
pub fn take_owed_stop() -> bool {
    owed_at(STOP_OWED.with(std::cell::Cell::take), platform::now_ms())
}

/// Whether a stop owed since `since` still holds at `now_ms`.
fn owed_at(since: Option<f64>, now_ms: f64) -> bool {
    since.is_some_and(|at| now_ms - at <= STOP_OWED_FOR_MS)
}

/// The signed-in account ended (sign-out, a refused session, another
/// account signing in): the switch, the count and any armed sleep timer
/// were that account's, so they go with it. The next player reads the new
/// account's switch.
pub fn account_ended(
    auto: Option<NextEpisodeAuto>,
    count: Option<Unattended>,
    sleep: Option<Sleep>,
) {
    let (mut had_switch, mut had_count, mut had_timer) = (false, false, false);
    let had_owed = take_owed_stop();
    if let Some(mut a) = auto.map(|a| a.0) {
        had_switch = a.peek().is_some();
        if had_switch {
            a.set(None);
        }
    }
    if let Some(mut c) = count.map(|c| c.0) {
        had_count = *c.peek() > 0;
        if had_count {
            c.set(0);
        }
    }
    if let Some(mut t) = sleep.map(|t| t.0) {
        had_timer = t.peek().is_some();
        if had_timer {
            t.set(None);
        }
    }
    platform::info(&format!(
        "pharos: up next: account ended switch_cleared={had_switch} count_cleared={had_count} sleep_timer_cleared={had_timer} owed_stop_cleared={had_owed}"
    ));
}

/// How many episodes in a row Up next has played by itself since the
/// viewer last pressed, clicked, tapped or typed anything in the player.
/// Kept by the app root, as each episode mounts a player of its own.
#[derive(Clone, Copy)]
pub struct Unattended(pub Signal<u32>);

impl Unattended {
    /// The viewer did something: the count starts over.
    pub fn input(mut self, source: &'static str) {
        let was = *self.0.peek();
        if was > 0 {
            platform::info(&format!(
                "pharos: still watching: count reset from={was} source={source}"
            ));
            self.0.set(0);
        }
    }

    /// Up next played the next episode by itself; returns the new count.
    pub fn advanced(mut self) -> u32 {
        let count = self.0.peek().saturating_add(1);
        self.0.set(count);
        count
    }

    /// The count, without subscribing.
    pub fn count(self) -> u32 {
        *self.0.peek()
    }
}

/// Whether the next Up next asks "Still watching?" after `count` automatic
/// moves in a row. A group is never asked: its members watch together
/// (FR-202).
pub fn asks(count: u32, in_group: bool) -> bool {
    !in_group && count >= STILL_WATCHING_AFTER
}

/// What the Up next card shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpNextMode {
    /// Counting down to the next episode, which then plays.
    #[default]
    Counting,
    /// "Play the next episode by itself" is off: the card names the next
    /// episode and waits for a press (FR-201).
    Waiting,
    /// "Still watching?" (FR-202).
    Asking,
}

impl UpNextMode {
    /// The mode for this episode's card.
    /// "Still watching?" is only asked when the switch is on: with it off
    /// nothing plays on by itself, so there is nothing to ask (ADR 0168).
    pub fn of(auto_next: bool, asking: bool) -> Self {
        if auto_next && asking {
            Self::Asking
        } else if auto_next {
            Self::Counting
        } else {
            Self::Waiting
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Counting => "counting",
            Self::Waiting => "waiting",
            Self::Asking => "asking",
        }
    }
}

/// How an Up next card resolved: the `outcome` field of the `upNext` event,
/// which the server counts in `pharos_up_next_total{outcome}`. The strings
/// match the server's closed set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// It played the next episode by itself.
    Played,
    /// It reached its end and waited, as the switch is off.
    Waited,
    /// It asked "Still watching?".
    Asked,
    /// The viewer answered the question (Keep watching or Stop).
    Answered,
    /// Nobody answered: the player stopped.
    TimedOut,
}

impl Outcome {
    pub const ALL: [Self; 5] = [
        Self::Played,
        Self::Waited,
        Self::Asked,
        Self::Answered,
        Self::TimedOut,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Played => "played",
            Self::Waited => "waited",
            Self::Asked => "asked",
            Self::Answered => "answered",
            Self::TimedOut => "timed_out",
        }
    }
}

/// The log line for an outcome, as the logs are queried.
pub fn outcome_line(outcome: Outcome, item: ItemRef, count: u32, detail: &str) -> String {
    format!(
        "pharos: up next: outcome={} item={item} count={count} {detail}",
        outcome.label()
    )
    .trim_end()
    .to_owned()
}

/// Logs `outcome` and sends it with the client telemetry (sent only when
/// the viewer opted in). `detail` is extra `key=value` text for the log and
/// the event's `detail` field.
pub fn report(outcome: Outcome, item: ItemRef, count: u32, detail: &str) {
    platform::info(&outcome_line(outcome, item, count, detail));
    platform::report_event(ClientEvent {
        kind: ClientEventKind::UpNext,
        level: ClientLevel::Info,
        route: platform::current_path(),
        fields: vec![
            ("outcome", outcome.label().to_owned()),
            ("count", count.to_string()),
            ("detail", detail.to_owned()),
        ],
    });
}

// ---- sleep timer (FR-204, FR-205) -----------------------------------------

/// The minute timers offered, for video and music alike.
pub const SLEEP_MINUTES: [u32; 6] = [15, 30, 45, 60, 90, 120];

/// How long playback fades before the timer pauses it.
pub const SLEEP_FADE_MS: u32 = 4_000;
/// Volume steps over the fade.
pub const SLEEP_FADE_STEPS: u32 = 16;

/// When the sleep timer pauses playback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SleepChoice {
    Off,
    Minutes(u32),
    /// At the end of the episode, film or song playing when it was set.
    EndOfItem,
}

impl SleepChoice {
    /// Every choice the menus offer, Off first.
    pub fn all() -> Vec<Self> {
        let mut out = vec![Self::Off];
        out.extend(SLEEP_MINUTES.map(Self::Minutes));
        out.push(Self::EndOfItem);
        out
    }

    /// The menu value: `off`, `30`, `end`.
    pub fn value(self) -> String {
        match self {
            Self::Off => "off".to_owned(),
            Self::Minutes(m) => m.to_string(),
            Self::EndOfItem => "end".to_owned(),
        }
    }

    /// The choice a menu value names; `None` for one no menu offers.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "off" => Some(Self::Off),
            "end" => Some(Self::EndOfItem),
            m => m
                .parse::<u32>()
                .ok()
                .filter(|m| SLEEP_MINUTES.contains(m))
                .map(Self::Minutes),
        }
    }

    /// The menu label; `what` names the item ("episode", "song").
    pub fn label(self, what: &str) -> String {
        match self {
            Self::Off => "Off".to_owned(),
            Self::Minutes(m) if m % 60 == 0 && m >= 60 => match m / 60 {
                1 => "1 hour".to_owned(),
                h => format!("{h} hours"),
            },
            Self::Minutes(m) => format!("{m} minutes"),
            Self::EndOfItem => format!("End of this {what}"),
        }
    }
}

/// The word for what an "end of this …" timer waits for.
pub fn item_word(episode: bool, audio: bool) -> &'static str {
    match (episode, audio) {
        (_, true) => "song",
        (true, false) => "episode",
        (false, false) => "video",
    }
}

/// An armed sleep timer. It lives at the app root, so the move to the next
/// episode or song, which mounts a new player, neither cancels nor resets
/// it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SleepSet {
    pub choice: SleepChoice,
    /// The item playing when it was set: an "end of this …" timer fires
    /// only at that item's end.
    pub item: ItemRef,
    /// For a minute timer, the wall-clock time it ends at.
    pub ends_at_ms: Option<f64>,
}

impl SleepSet {
    /// The timer for `choice` set now, on `item`; `None` for Off.
    pub fn new(choice: SleepChoice, item: ItemRef, now_ms: f64) -> Option<Self> {
        let ends_at_ms = match choice {
            SleepChoice::Off => return None,
            SleepChoice::Minutes(m) => Some(now_ms + f64::from(m) * 60_000.0),
            SleepChoice::EndOfItem => None,
        };
        Some(Self {
            choice,
            item,
            ends_at_ms,
        })
    }

    /// Milliseconds a minute timer has left at `now_ms`, 0 once due.
    pub fn left_ms(&self, now_ms: f64) -> Option<u64> {
        self.ends_at_ms.map(|end| {
            if end > now_ms {
                (end - now_ms) as u64
            } else {
                0
            }
        })
    }

    /// An "End of this …" timer set on another item than `item`.
    pub fn stale_on(&self, item: ItemRef) -> bool {
        self.choice == SleepChoice::EndOfItem && self.item != item
    }

    /// Whether this timer stops playback at the end of `item`.
    pub fn ends_with(&self, item: ItemRef) -> bool {
        self.choice == SleepChoice::EndOfItem && self.item == item
    }

    /// The token logged for the choice: `30m`, `end`.
    pub fn token(&self) -> String {
        match self.choice {
            SleepChoice::Off => "off".to_owned(),
            SleepChoice::Minutes(m) => format!("{m}m"),
            SleepChoice::EndOfItem => "end".to_owned(),
        }
    }
}

/// The armed timer, if any, shared by the video and music players.
#[derive(Clone, Copy)]
pub struct Sleep(pub Signal<Option<SleepSet>>);

impl Sleep {
    /// The viewer picked `choice` while `item` played.
    pub fn choose(mut self, choice: SleepChoice, item: ItemRef, from: &'static str) {
        let set = SleepSet::new(choice, item, platform::wall_clock_ms());
        platform::info(&format!(
            "pharos: ui_action sleep_timer set={} item={item} from={from}",
            set.map_or_else(|| "off".to_owned(), |s| s.token())
        ));
        self.0.set(set);
    }

    /// The armed timer, copied out of the signal, so no read guard is held
    /// while the caller writes it (`fired`, `moved_to`).
    pub fn armed(self) -> Option<SleepSet> {
        *self.0.peek()
    }

    /// The armed timer when it stops at the end of `item`.
    pub fn ending_with(self, item: ItemRef) -> Option<SleepSet> {
        self.armed().filter(|set| set.ends_with(item))
    }

    /// `item` started playing: an "End of this …" timer set on another item
    /// is dropped, so it never shows as armed for this one. Minute timers
    /// carry on.
    pub fn moved_to(mut self, item: ItemRef) {
        let Some(set) = self.armed().filter(|set| set.stale_on(item)) else {
            return;
        };
        platform::info(&format!(
            "pharos: ui_action sleep_timer cleared={} item={} reason=item_changed now={item}",
            set.token(),
            set.item
        ));
        self.0.set(None);
    }

    /// The timer fired on `item`: logged once, then cleared.
    pub fn fired(mut self, set: SleepSet, item: ItemRef, at_ms: u64) {
        platform::info(&format!(
            "pharos: ui_action sleep_timer fired={} item={item} position_ms={at_ms}",
            set.token()
        ));
        if *self.0.peek() == Some(set) {
            self.0.set(None);
        }
    }
}

/// What a running timer shows beside its menu (FR-205): "23 min left",
/// "Under a minute left", "Pauses at the end".
pub fn sleep_status(set: &SleepSet, now_ms: f64) -> String {
    match set.left_ms(now_ms) {
        None => "Pauses at the end".to_owned(),
        Some(ms) if ms < 60_000 => "Under a minute left".to_owned(),
        Some(ms) => format!("{} min left", ms.div_ceil(60_000)),
    }
}

/// The volume at step `step` of [`SLEEP_FADE_STEPS`], from `from` to 0.
pub fn fade_volume(from: f64, step: u32) -> f64 {
    let left = SLEEP_FADE_STEPS.saturating_sub(step);
    from * f64::from(left) / f64::from(SLEEP_FADE_STEPS)
}

/// A menu row that shows the running timer's status and ticks it: one
/// render a quarter minute, not one per playback tick.
#[component]
pub fn SleepStatus(set: SleepSet) -> Element {
    let mut now = use_signal(platform::wall_clock_ms);
    use_future(move || async move {
        loop {
            platform::sleep_ms(15_000).await;
            now.set(platform::wall_clock_ms());
        }
    });
    let text = sleep_status(&set, now());
    rsx! {
        span { class: "pharos-sleep-status", role: "timer", "{text}" }
    }
}

/// The music queue panel's sleep timer (051 FR-204, FR-205): the same
/// choices as the player's, "End of this song" among them, and the time
/// left beside it while it runs. Nothing changes on the listen view itself.
#[component]
pub fn QueueSleep(playing: Option<ItemRef>) -> Element {
    let Some(timer) = try_use_context::<Sleep>() else {
        return rsx! {};
    };
    // An "End of this song" set on another song is not this song's.
    let set = timer.0().filter(|s| playing.is_some_and(|p| !s.stale_on(p)));
    let current = set.map_or(SleepChoice::Off, |s| s.choice);
    rsx! {
        div { class: "pharos-queue-sleep",
            label { class: "pharos-queue-sleep-label", r#for: "pharos-queue-sleep", "Sleep" }
            select {
                id: "pharos-queue-sleep",
                class: "pharos-track-picker pharos-sleep-picker",
                disabled: playing.is_none(),
                onchange: move |evt: FormEvent| {
                    if let (Some(choice), Some(item)) = (SleepChoice::parse(&evt.value()), playing) {
                        timer.choose(choice, item, "queue");
                    }
                },
                for each in SleepChoice::all() {
                    option {
                        key: "{each.value()}",
                        value: "{each.value()}",
                        selected: each == current,
                        {each.label("song")}
                    }
                }
            }
            if let Some(set) = set {
                SleepStatus { key: "{set.token()}-{set.item}", set }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn the_switch_is_on_unless_stored_off() {
        assert!(plays_next_by_itself(""));
        assert!(plays_next_by_itself("true"));
        assert!(!plays_next_by_itself("false"));
        assert_eq!(next_episode_value(false), "false");
        assert_eq!(next_episode_value(true), "true");
    }

    #[test]
    fn still_watching_asks_after_three_moves_and_never_a_group() {
        assert!(!asks(0, false));
        assert!(!asks(STILL_WATCHING_AFTER - 1, false));
        assert!(asks(STILL_WATCHING_AFTER, false));
        assert!(asks(STILL_WATCHING_AFTER + 4, false));
        assert!(!asks(STILL_WATCHING_AFTER, true));
    }

    #[test]
    fn the_card_asks_before_it_waits_and_waits_before_it_counts() {
        assert_eq!(UpNextMode::of(true, false), UpNextMode::Counting);
        assert_eq!(UpNextMode::of(false, false), UpNextMode::Waiting);
        assert_eq!(UpNextMode::of(true, true), UpNextMode::Asking);
        assert_eq!(UpNextMode::of(false, true), UpNextMode::Waiting);
    }

    #[test]
    fn an_end_of_item_timer_is_stale_on_another_item_and_a_minute_timer_never() {
        let (a, b) = (ItemRef::Real(1), ItemRef::Real(2));
        let end = SleepSet {
            choice: SleepChoice::EndOfItem,
            item: a,
            ends_at_ms: None,
        };
        assert!(!end.stale_on(a));
        assert!(end.stale_on(b));
        let mins = SleepSet {
            choice: SleepChoice::Minutes(30),
            item: a,
            ends_at_ms: Some(1_800_000.0),
        };
        assert!(!mins.stale_on(b));
    }

    /// Gapless playback: the next song's paused view letting go must not
    /// release the playing song's want (051 FR-206).
    #[test]
    fn one_view_letting_go_keeps_another_views_wake() {
        let mut w = WakeWants::default();
        let (playing, ahead) = (w.join(), w.join());
        assert_eq!(w.set(playing, Some("listen")), Some(Some("listen")));
        assert_eq!(w.set(ahead, None), None);
        assert_eq!(w.set(ahead, Some("listen")), None);
        assert_eq!(w.set(playing, None), None);
        assert_eq!(w.set(ahead, None), Some(None));
    }

    /// A cut-off fade's stop is taken once, by the next player.
    #[test]
    fn an_owed_stop_is_taken_once() {
        assert!(!take_owed_stop());
        owe_stop();
        assert!(take_owed_stop());
        assert!(!take_owed_stop());
        // A play long after is the viewer's own.
        assert!(owed_at(Some(0.0), STOP_OWED_FOR_MS));
        assert!(!owed_at(Some(0.0), STOP_OWED_FOR_MS + 1.0));
    }

    /// The server counts these strings; a renamed one lands in `unknown`.
    #[test]
    fn outcome_labels_are_the_servers_and_distinct() {
        let labels = Outcome::ALL.map(Outcome::label);
        assert_eq!(
            labels,
            ["played", "waited", "asked", "answered", "timed_out"]
        );
        assert_eq!(labels.iter().collect::<HashSet<_>>().len(), labels.len());
    }

    #[test]
    fn the_outcome_line_names_its_outcome_item_and_count() {
        assert_eq!(
            outcome_line(Outcome::TimedOut, ItemRef::Real(7), 3, "waited_ms=60000"),
            "pharos: up next: outcome=timed_out item=7 count=3 waited_ms=60000"
        );
        assert_eq!(
            outcome_line(Outcome::Asked, ItemRef::Real(7), 3, ""),
            "pharos: up next: outcome=asked item=7 count=3"
        );
    }

    #[test]
    fn every_sleep_choice_round_trips_through_its_menu_value() {
        for choice in SleepChoice::all() {
            assert_eq!(SleepChoice::parse(&choice.value()), Some(choice));
        }
        assert_eq!(SleepChoice::parse("7"), None);
        assert_eq!(SleepChoice::parse(""), None);
    }

    #[test]
    fn sleep_labels_read_as_durations() {
        assert_eq!(SleepChoice::Off.label("song"), "Off");
        assert_eq!(SleepChoice::Minutes(45).label("song"), "45 minutes");
        assert_eq!(SleepChoice::Minutes(60).label("song"), "1 hour");
        assert_eq!(SleepChoice::Minutes(90).label("song"), "90 minutes");
        assert_eq!(SleepChoice::Minutes(120).label("song"), "2 hours");
        assert_eq!(
            SleepChoice::EndOfItem.label(item_word(true, false)),
            "End of this episode"
        );
        assert_eq!(
            SleepChoice::EndOfItem.label(item_word(false, true)),
            "End of this song"
        );
    }

    #[test]
    fn a_minute_timer_counts_down_and_an_end_timer_waits_for_its_item() {
        let item = ItemRef::Real(1);
        assert_eq!(SleepSet::new(SleepChoice::Off, item, 0.0), None);
        let Some(m) = SleepSet::new(SleepChoice::Minutes(15), item, 1_000.0) else {
            panic!("a minute timer is armed");
        };
        assert_eq!(m.left_ms(1_000.0), Some(900_000));
        assert_eq!(m.left_ms(1_000_000.0), Some(0));
        assert!(!m.ends_with(item));
        assert_eq!(sleep_status(&m, 1_000.0), "15 min left");
        assert_eq!(
            sleep_status(&m, 1_000.0 + 14.5 * 60_000.0),
            "Under a minute left"
        );
        assert_eq!(sleep_status(&m, 1_000.0 + 60_001.0), "14 min left");
        let Some(e) = SleepSet::new(SleepChoice::EndOfItem, item, 0.0) else {
            panic!("an end timer is armed");
        };
        assert_eq!(e.left_ms(5.0), None);
        assert!(e.ends_with(item));
        assert!(!e.ends_with(ItemRef::Real(2)));
        assert_eq!(sleep_status(&e, 0.0), "Pauses at the end");
    }

    #[test]
    fn the_fade_steps_down_to_silence() {
        assert_eq!(fade_volume(0.8, 0), 0.8);
        assert_eq!(fade_volume(0.8, SLEEP_FADE_STEPS / 2), 0.4);
        assert_eq!(fade_volume(0.8, SLEEP_FADE_STEPS), 0.0);
        assert_eq!(fade_volume(0.8, SLEEP_FADE_STEPS + 3), 0.0);
    }

    /// The signal (ODD step 3): each outcome is a log line naming it, and
    /// the same call sends the `upNext` event the server counts. Disarm
    /// check: without the `info` in `report` this fails.
    #[test]
    fn a_report_logs_its_outcome() {
        let _ = platform::take_info_lines();
        report(Outcome::Asked, ItemRef::Real(3), 3, "at_ms=5");
        let lines = platform::take_info_lines();
        assert!(
            lines
                .iter()
                .any(|l| l == "pharos: up next: outcome=asked item=3 count=3 at_ms=5"),
            "{lines:?}"
        );
    }

    /// FR-202: three moves by itself and the next Up next asks; any input
    /// starts the count over, and says so once.
    #[test]
    fn input_starts_the_count_over() {
        fn app() -> Element {
            let u = use_context_provider(|| Unattended(Signal::new(0)));
            use_hook(move || {
                for _ in 0..STILL_WATCHING_AFTER {
                    u.advanced();
                }
                assert!(asks(u.count(), false));
                let _ = platform::take_info_lines();
                u.input("key");
                u.input("pointer");
                assert_eq!(u.count(), 0);
                assert!(!asks(u.count(), false));
                let lines = platform::take_info_lines();
                assert_eq!(
                    lines,
                    vec!["pharos: still watching: count reset from=3 source=key".to_owned()]
                );
            });
            rsx! {}
        }
        let mut dom = VirtualDom::new(app);
        dom.rebuild_in_place();
    }
}
