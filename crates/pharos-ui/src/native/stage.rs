//! The stage (spec 020): one playback for the whole session, shown full on
//! the watch route and as a floating window or a mini bar everywhere else.
//!
//! The stage is the one place the player is mounted. It sits beside the
//! routed screen, not in it, so leaving the watch page changes the stage's
//! view (a class) rather than unmounting the player and its stream.

use dioxus::prelude::*;
use pharos_client::api::ItemRef;

use super::group_app::Together;
use super::listen::{Icon, QueuePanel, ICON_FLOAT, ICON_PIP, ICON_QUEUE_NEXT, QUEUE_PANEL_ID};
use super::platform;
use super::playback::{position_at, MediaState};
use super::queue::{QueueAction, QueueCtx};
use super::route::Route;
use super::views::{Nav, MAIN_ID};
use super::watch_view::Control;

/// The stage element, for its size while dragging.
pub const STAGE_ID: &str = "pharos-stage";
/// Where the floating window was dropped, kept for the tab (FR-006).
const SPOT_KEY: &str = "pharos.stage.spot";
/// The view used when the player is not full, kept for the tab.
const VIEW_KEY: &str = "pharos.stage.view";
/// The floating window's width once resized, kept for the tab.
const WIDTH_KEY: &str = "pharos.stage.width";
/// The floating window's drag handle.
const STRIP_CLASS: &str = "pharos-stage-strip";
/// The stage bar's Expand button, where a TV's focus lands as the player
/// goes compact (B1031).
pub const STAGE_EXPAND_ID: &str = "pharos-stage-expand";
/// The stage bar's queue button, where Escape in the docked queue puts the
/// focus back.
pub const STAGE_QUEUE_ID: &str = "pharos-stage-queue";
/// Whether the D-pad's spatial focus is the only way round the page (a TV):
/// the floating window's strip is then no focus stop, as its arrows would
/// move the window rather than the focus (B1031).
fn remote_focus() -> bool {
    super::shell::current().remote_driven()
}
/// How far an arrow key moves the floating window, in px (FR-007).
pub const KEY_STEP_PX: f64 = 16.0;
/// The narrowest the floating window resizes to, in px: the strip's
/// buttons with picture-in-picture need about 15rem.
pub const MIN_WIDTH_PX: f64 = 240.0;
/// How a video window's height follows its width: the picture is 16:9.
const VIDEO_ASPECT: f64 = 9.0 / 16.0;

/// Whether leaving a video's full view stops it: only on the remote-driven TV.
/// The phone shell is also Android but keeps its compact player.
fn stops_video() -> bool {
    remote_focus()
}

/// How the player is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    /// The watch page or the now-playing screen.
    Full,
    /// A small window that can be dragged anywhere on the page.
    Floating,
    /// A bar along the bottom of the shell.
    Mini,
}

impl View {
    pub fn label(self) -> &'static str {
        match self {
            View::Full => "full",
            View::Floating => "floating",
            View::Mini => "mini",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "floating" => Some(View::Floating),
            "mini" => Some(View::Mini),
            _ => None,
        }
    }
}

/// The floating window's place: how far across and down the room left
/// around it it sits, each in 0..=1. As fractions of the room, not of the
/// viewport, a resize can never push the window off the page (FR-006).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spot {
    pub x: f64,
    pub y: f64,
}

impl Default for Spot {
    /// The bottom-right corner.
    fn default() -> Self {
        Spot { x: 1.0, y: 1.0 }
    }
}

impl Spot {
    fn clamped(x: f64, y: f64) -> Self {
        let unit = |v: f64| {
            if v.is_finite() {
                v.clamp(0.0, 1.0)
            } else {
                0.0
            }
        };
        Spot {
            x: unit(x),
            y: unit(y),
        }
    }

    /// The window's top-left, in px, for a viewport and window size. A
    /// window bigger than the viewport pins to the top-left.
    pub fn origin(self, viewport: (f64, f64), window: (f64, f64)) -> (f64, f64) {
        let room = |v: f64, w: f64| (v - w).max(0.0);
        (
            self.x * room(viewport.0, window.0),
            self.y * room(viewport.1, window.1),
        )
    }

    /// The spot for a window whose top-left is at `origin` px.
    pub fn at(origin: (f64, f64), viewport: (f64, f64), window: (f64, f64)) -> Self {
        let frac = |o: f64, v: f64, w: f64| {
            let room = v - w;
            if room > 0.0 {
                o / room
            } else {
                0.0
            }
        };
        Spot::clamped(
            frac(origin.0, viewport.0, window.0),
            frac(origin.1, viewport.1, window.1),
        )
    }

    /// The spot after moving the window by `delta` px from this one.
    pub fn moved(self, delta: (f64, f64), viewport: (f64, f64), window: (f64, f64)) -> Self {
        let (x, y) = self.origin(viewport, window);
        Spot::at((x + delta.0, y + delta.1), viewport, window)
    }

    fn encode(self) -> String {
        format!("{:.4},{:.4}", self.x, self.y)
    }

    fn decode(s: &str) -> Option<Self> {
        let (x, y) = s.split_once(',')?;
        Some(Spot::clamped(
            x.trim().parse().ok()?,
            y.trim().parse().ok()?,
        ))
    }
}

/// The floating window's resize handle: a top corner, over the video (the
/// strip along the bottom carries Close), on the side away from the edge
/// the window sits nearest. A resize keeps the opposite bottom corner put.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grip {
    pub left: bool,
}

impl Grip {
    pub fn for_spot(spot: Spot) -> Self {
        Grip {
            left: spot.x >= 0.5,
        }
    }

    pub fn label(self) -> &'static str {
        if self.left {
            "top-left"
        } else {
            "top-right"
        }
    }
}

/// A resize of the floating window: its new width and the spot that keeps
/// the corner opposite `grip` where it was.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Resized {
    pub width: f64,
    pub spot: Spot,
}

/// The floating video window `window` px at `spot`, its `grip` moved by
/// `delta` px. The height is tied to the width, so the width follows the
/// pointer along whichever axis it moved further, within [`MIN_WIDTH_PX`]
/// and the viewport's width and height.
pub fn resized(
    spot: Spot,
    grip: Grip,
    delta: (f64, f64),
    viewport: (f64, f64),
    window: (f64, f64),
) -> Resized {
    let along_x = if grip.left { -delta.0 } else { delta.0 };
    let along_y = -delta.1 / VIDEO_ASPECT;
    let grow = if along_y.abs() > along_x.abs() {
        along_y
    } else {
        along_x
    };
    let widest = viewport
        .0
        .min(window.0 + (viewport.1 - window.1) / VIDEO_ASPECT);
    let width = (window.0 + grow)
        .min(widest)
        .max(MIN_WIDTH_PX)
        .min(viewport.0);
    let height = window.1 + (width - window.0) * VIDEO_ASPECT;
    let (x, y) = spot.origin(viewport, window);
    let origin = (
        if grip.left { x + window.0 - width } else { x },
        y + window.1 - height,
    );
    Resized {
        width,
        spot: Spot::at(origin, viewport, (width, height)),
    }
}

fn decode_width(s: &str) -> Option<f64> {
    s.trim()
        .parse::<f64>()
        .ok()
        .filter(|w| w.is_finite() && *w >= MIN_WIDTH_PX)
}

/// What plays and how it is shown.
#[derive(Debug, Clone, PartialEq)]
pub struct Stage {
    /// The item playing; none when nothing is.
    pub item: Option<ItemRef>,
    /// The [`Stage::play`] whose start the play queue has heard
    /// (`Queue::started`): until it has, the queue still holds the entry
    /// that start will take (CR #1618).
    pub heard: Option<u32>,
    /// The same for the video queue, whose entry a play takes as its screen
    /// mounts (V853): from then on that play takes none.
    pub heard_video: Option<u32>,
    pub view: View,
    /// The view to use when the player leaves full: floating or mini.
    pub compact: View,
    pub spot: Spot,
    /// The floating window's width in px once resized; none is the default.
    pub width: Option<f64>,
    /// Counts the items played, so each one mounts its own player even when
    /// an item comes round again.
    pub play: u32,
    /// The song handing over to the next one, kept mounted until the next
    /// is ready and, with a crossfade, until it has faded out.
    pub handoff: Option<Handoff>,
    /// The song that follows the playing one, mounted ahead of its end so it
    /// is negotiated and loaded, paused, when the playing one ends (gapless,
    /// ADR 0161).
    pub next: Option<Next>,
    /// Whether the item playing is a film or an episode, as its player
    /// reported on mounting: on the TV, leaving its full view stops it.
    pub video: bool,
    /// A play someone started from a page while the player was compact:
    /// if its item turns out to be a video, it opens full (B1411).
    pub lift: bool,
}

impl Default for Stage {
    fn default() -> Self {
        Stage {
            item: None,
            view: View::Full,
            compact: View::Floating,
            spot: Spot::default(),
            width: None,
            play: 0,
            handoff: None,
            next: None,
            video: false,
            lift: false,
            heard: None,
            heard_video: None,
        }
    }
}

/// A song handing the stage over to the next: its player stays mounted
/// beside the next one's, so the screen never drops to a loading state
/// between songs and the two can overlap for a crossfade.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Handoff {
    pub from: ItemRef,
    /// The [`Stage::play`] the song was mounted as.
    pub from_play: u32,
    /// How long the two overlap; 0 is a cut once the next is ready.
    pub fade_ms: u64,
    /// The next song's playback is negotiated: its screen shows, the
    /// handing-over one is hidden.
    pub ready: bool,
}

/// A song mounted ahead of the playing one's end (ADR 0161).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Next {
    pub id: ItemRef,
    /// The [`Stage::play`] it takes when it starts: one past the playing
    /// one's, so its player keeps its key as it becomes the playing one.
    pub play: u32,
    /// Its playback is negotiated: it can start at once.
    pub negotiated: bool,
}

impl Stage {
    /// The stage as this tab left it: where the window was and which compact
    /// view it used. Nothing plays after a reload.
    pub fn restore() -> Self {
        let read = |key: &str| platform::session_get(key).unwrap_or_default();
        Stage {
            compact: read(VIEW_KEY)
                .as_deref()
                .and_then(View::parse)
                .unwrap_or(View::Floating),
            spot: read(SPOT_KEY)
                .as_deref()
                .and_then(Spot::decode)
                .unwrap_or_default(),
            width: read(WIDTH_KEY).as_deref().and_then(decode_width),
            ..Stage::default()
        }
        .docked_on_tv()
    }

    /// The Android TV app's compact player is always the bar along the
    /// bottom: a remote cannot drag the floating window off what it covers.
    fn docked_on_tv(mut self) -> Self {
        if super::shell::current().remote_driven() {
            self.compact = View::Mini;
        }
        self
    }

    /// Whether something plays outside the full view.
    pub fn compact_shown(&self) -> bool {
        self.item.is_some() && self.view != View::Full
    }

    /// Follow a route change: the watch route shows its item full; leaving
    /// it shrinks the player to the compact view. Returns the view change,
    /// if any, for the log.
    pub fn follow(&mut self, route: &Route) -> Option<View> {
        self.follow_in(route, stops_video())
    }

    fn follow_in(&mut self, route: &Route, stops_video: bool) -> Option<View> {
        let before = (self.item, self.view);
        self.lift = false;
        match route {
            Route::Watch(id) => {
                self.set_item(*id);
                self.view = View::Full;
            }
            // The TV stops a video there, as TV apps do: a remote cannot
            // watch one in the bar and use the page at once (Alison, 2026-11-08).
            _ if self.item.is_some() && self.view == View::Full && self.video && stops_video => {
                self.close()
            }
            _ if self.item.is_some() && self.view == View::Full => self.view = self.compact,
            _ => {}
        }
        (before != (self.item, self.view)).then_some(self.view)
    }

    /// The stage after a route change, when anything about it changed (the
    /// view, the item or a pending lift), with the view change for the log.
    pub fn routed(&self, route: &Route) -> Option<(Stage, Option<View>)> {
        let mut next = self.clone();
        let view = next.follow(route);
        (next != *self).then_some((next, view))
    }

    /// Signed in again: sign-in closed the player, so a watch route that
    /// never changed puts its item back. A player already on stage, or any
    /// other route, is left alone.
    pub fn resume(&mut self, route: &Route) -> Option<View> {
        if self.item.is_some() || !matches!(route, Route::Watch(_)) {
            return None;
        }
        self.follow(route)
    }

    /// Whether a navigation to `to` is a play the stage takes in place: a
    /// watch route while the player is compact (FR-001). The route stays
    /// where it is and the stage plays `to`'s item in its current view.
    ///
    /// `asked` is a play someone started (a Play, Resume or Watch link), not
    /// the queue moving on. Asking for the video already in the compact
    /// player is let through, so the watch route shows it full; any other
    /// asked play is taken and marked to open full if it mounts as a video
    /// (B1411).
    pub fn takes(&mut self, to: &Route, asked: bool) -> bool {
        let Route::Watch(id) = to else {
            return false;
        };
        if !self.compact_shown() {
            return false;
        }
        if asked && self.video && self.item == Some(*id) {
            return false;
        }
        self.set_item(*id);
        self.lift = asked;
        true
    }

    /// The playing item's player mounted, as a video or not. Returns true
    /// when a play taken in place by [`Stage::takes`] is a video and so now
    /// shows full; the caller moves the route to its watch page.
    pub fn mounted(&mut self, video: bool) -> bool {
        self.video = video;
        let lift = std::mem::take(&mut self.lift) && video && self.compact_shown();
        if lift {
            self.view = View::Full;
        }
        lift
    }

    /// Play from the start was pressed on `id`. When it is already playing
    /// (in the bar, say) the route change mounts nothing, so the play is made
    /// a new one and its player mounts again to negotiate from 0.
    pub fn start_over(&mut self, id: ItemRef) {
        if self.item == Some(id) {
            self.handoff = None;
            self.next = None;
            self.play = self.play.wrapping_add(1);
        }
    }

    /// Play `id`. Another item is a new play; a handoff only survives as the
    /// item it was made for leaves.
    fn set_item(&mut self, id: ItemRef) {
        if self.item == Some(id) {
            // Nothing leaves, so nothing hands over.
            if self.handoff.is_some_and(|h| h.from_play == self.play) {
                self.handoff = None;
            }
            return;
        }
        if self.handoff.is_some_and(|h| h.from_play != self.play) {
            // An older handoff gives way to this one.
            self.handoff = None;
        }
        self.item = Some(id);
        // The song mounted ahead becomes the playing one under the same key,
        // so its loaded player carries on; any other item drops it.
        match self.next.take() {
            Some(next) if next.id == id => {
                self.play = next.play;
                if next.negotiated {
                    self.ready(self.play);
                }
            }
            _ => self.play = self.play.wrapping_add(1),
        }
    }

    /// Mount `id` ahead of the end of `from`, the song playing, so it is
    /// ready the moment `from` ends. Refused (false) unless `from` plays and
    /// nothing hands over; asking again for the same song keeps its player.
    pub fn prepare(&mut self, from: ItemRef, id: ItemRef) -> bool {
        if self.item != Some(from) || id == from || self.handoff.is_some() {
            return false;
        }
        if self.next.is_some_and(|n| n.id == id) {
            return true;
        }
        self.next = Some(Next {
            id,
            play: self.play.wrapping_add(1),
            negotiated: false,
        });
        true
    }

    /// Unmount the song mounted ahead: the queue moved on, or the listener
    /// skipped or seeked away from the end.
    pub fn drop_next(&mut self) -> Option<ItemRef> {
        self.next.take().map(|n| n.id)
    }

    /// The song mounted ahead as `play` has its playback negotiated.
    pub fn next_negotiated(&mut self, play: u32) {
        if let Some(n) = self.next.as_mut().filter(|n| n.play == play) {
            n.negotiated = true;
        }
    }

    /// The song mounted ahead, with the key its player mounts under: the
    /// key it keeps as the playing one.
    pub fn upcoming(&self) -> Option<(Next, String)> {
        self.next.map(|n| (n, format!("{}:{}", n.id, n.play)))
    }

    /// The key the playing item's player mounts under: one per play.
    pub fn key(&self) -> Option<String> {
        self.item.map(|id| format!("{id}:{}", self.play))
    }

    /// Mark the playing song (`from`) as handing over to whatever plays next,
    /// overlapping it by `fade_ms`. Ignored unless `from` is playing.
    pub fn hand_off(&mut self, from: ItemRef, fade_ms: u64) {
        if self.item != Some(from) {
            return;
        }
        self.handoff = Some(Handoff {
            from,
            from_play: self.play,
            fade_ms,
            ready: false,
        });
    }

    /// The song handing over, once the next one plays; with its key.
    pub fn outgoing(&self) -> Option<(Handoff, String)> {
        self.handoff
            .filter(|h| h.from_play != self.play)
            .map(|h| (h, format!("{}:{}", h.from, h.from_play)))
    }

    /// The next song's playback is negotiated (`play` is its play): show it.
    /// Without a fade the handing-over song goes at once.
    pub fn ready(&mut self, play: u32) {
        if play != self.play {
            return;
        }
        match self.outgoing() {
            Some((h, _)) if h.fade_ms == 0 => self.handoff = None,
            Some(_) => {
                if let Some(h) = self.handoff.as_mut() {
                    h.ready = true;
                }
            }
            None => {}
        }
    }

    /// The handing-over song mounted as `from_play` has faded out.
    pub fn faded(&mut self, from_play: u32) {
        if self.handoff.is_some_and(|h| h.from_play == from_play) {
            self.handoff = None;
        }
    }

    /// Show the player as `view`. A compact view is remembered for next time.
    pub fn show(&mut self, view: View) {
        self.view = view;
        if view != View::Full {
            self.compact = view;
            store(VIEW_KEY, view.label());
        }
    }

    /// Put the floating window at `spot`.
    pub fn place(&mut self, spot: Spot) {
        self.spot = spot;
    }

    /// Remember the floating window's spot for the tab: at the end of a
    /// drag, not on every move.
    pub fn keep_spot(&self) {
        store(SPOT_KEY, &self.spot.encode());
    }

    /// Resize the floating window.
    pub fn resize(&mut self, to: Resized) {
        self.width = Some(to.width);
        self.spot = to.spot;
    }

    /// Remember the floating window's size and spot for the tab, at the end
    /// of a resize.
    pub fn keep_size(&self) {
        if let Some(w) = self.width {
            store(WIDTH_KEY, &format!("{w:.0}"));
        }
        self.keep_spot();
    }

    /// The queue has heard play `play` start.
    pub fn queue_heard(&mut self, play: u32) {
        self.heard = Some(play);
    }

    /// The video queue has had play `play`'s take.
    pub fn video_queue_heard(&mut self, play: u32) {
        self.heard_video = Some(play);
    }

    /// The item playing once the queue (the video queue when `video`) has
    /// heard its start, so it will not take an entry from that queue again;
    /// none before, or when nothing plays.
    pub fn started_item(&self, video: bool) -> Option<ItemRef> {
        let heard = if video { self.heard_video } else { self.heard };
        if heard == Some(self.play) {
            self.item
        } else {
            None
        }
    }

    /// Stop showing anything. A song gap being timed ends with it: a
    /// later play is the listener's, not a hand-over (B1543).
    pub fn close(&mut self) {
        super::song_gap::cancel();
        self.video = false;
        self.lift = false;
        self.item = None;
        self.view = View::Full;
        self.handoff = None;
        self.next = None;
    }
}

fn store(key: &str, value: &str) {
    if let Err(e) = platform::session_set(key, value) {
        platform::warn(&format!("pharos: stage {key} not stored error={e}"));
    }
}

/// The app's stage, provided by the page root.
#[derive(Clone, Copy)]
pub struct StageCtx(pub Signal<Stage>);

/// What the stage's controls do, beyond the player's own [`Control`]s.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StageAction {
    /// One of the player's controls: play/pause, previous, next.
    Player(Control),
    /// Show the player as this view.
    Show(View),
    /// Stop and close the player.
    Close,
    /// Move the floating window to this spot.
    Place(Spot),
    /// Remember where the floating window is (a drag or key move ended).
    Keep,
    /// Dock or undock the queue beside the compact player (B900/V852).
    Queue,
}

/// Whether the queue is docked beside the compact player, shared by every
/// player on the stage so a song handing over keeps it (B900/V852).
#[derive(Clone, Copy)]
pub struct QueueDock(pub Signal<bool>);

/// What the stage logs when the docked queue opens or closes.
pub fn dock_line(open: bool, view: View, upcoming: usize) -> String {
    format!(
        "pharos: stage queue shown={open} view={} upcoming={upcoming}",
        view.label()
    )
}

/// The compact player's queue button: how many songs wait, and whether the
/// docked queue is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueButton {
    pub count: usize,
    pub open: bool,
}

/// A drag in progress: where the pointer and the window started.
#[derive(Debug, Clone, Copy)]
struct Drag {
    pointer: (f64, f64),
    from: Spot,
}

/// Whether the strip is a focus stop whose arrows move the window: the
/// floating window's, unless the arrows are a TV's only way between
/// controls (B1031).
fn strip_movable(floating: bool, remote_focus: bool) -> bool {
    floating && !remote_focus
}

/// Whether the floating window shows its resize grip: not on a TV, where
/// the grip would be one more focus stop over the picture whose arrows
/// resize the window rather than move the focus (B1031).
pub fn grip_shown(floating: bool) -> bool {
    floating && !remote_focus()
}

/// The compact player's chrome: the title strip (the drag handle of the
/// floating window), the transport and a thin progress line. Drawn by the
/// player over its own media element, which stays where it is.
#[component]
pub fn StageBar(
    view: View,
    title: String,
    image: Option<String>,
    media: MediaState,
    runtime_ms: u64,
    /// Offer the browser's picture-in-picture window (a video, where the
    /// browser has one).
    pip: bool,
    previous: Option<ItemRef>,
    next: Option<ItemRef>,
    error: Option<String>,
    on_action: EventHandler<StageAction>,
    /// The position as a signal, when the player keeps it apart from `media`
    /// (B815).
    #[props(default)]
    live_position: Option<Signal<u64>>,
    /// Music's queue button (B900/V852); none for a video.
    #[props(default)]
    queue: Option<QueueButton>,
    /// Whole seconds until the next video plays, while "Up next" counts
    /// down: one line with Cancel in place of the card (038 FR-406).
    #[props(default)]
    up_next_in: Option<u64>,
) -> Element {
    let media = MediaState {
        position_ms: live_position.map_or(media.position_ms, |s| s()),
        ..media
    };
    let mut drag = use_signal(|| None::<Drag>);
    let StageCtx(stage) = use_context::<StageCtx>();
    let spot = stage.read().spot;
    let total = match media.duration_ms {
        0 => runtime_ms,
        d => d,
    };
    #[allow(clippy::cast_precision_loss)]
    let played = if total > 0 {
        (media.position_ms as f64 / total as f64 * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };
    let floating = view == View::Floating;
    let room = || (platform::viewport(), platform::element_size(STAGE_ID));
    let place = move |delta: (f64, f64), from: Spot| {
        let (viewport, window) = room();
        from.moved(delta, viewport, window)
    };
    let on_strip_key = move |evt: KeyboardEvent| {
        // Only on the strip itself; a focused button keeps its own keys.
        if !strip_movable(floating, remote_focus()) || !platform::key_on_itself(&evt, STRIP_CLASS) {
            return;
        }
        let delta = match evt.key() {
            Key::Named(NamedKey::ArrowLeft) => (-KEY_STEP_PX, 0.0),
            Key::Named(NamedKey::ArrowRight) => (KEY_STEP_PX, 0.0),
            Key::Named(NamedKey::ArrowUp) => (0.0, -KEY_STEP_PX),
            Key::Named(NamedKey::ArrowDown) => (0.0, KEY_STEP_PX),
            _ => return,
        };
        evt.prevent_default();
        on_action.call(StageAction::Place(place(delta, spot)));
        on_action.call(StageAction::Keep);
    };
    let label = if media.paused { "Play" } else { "Pause" };
    rsx! {
        div {
            class: "pharos-stage-bar",
            "data-view": view.label(),
            div {
                class: STRIP_CLASS,
                tabindex: if strip_movable(floating, remote_focus()) { "0" } else { "-1" },
                aria_label: if strip_movable(floating, remote_focus()) { "Move the player with the arrow keys" },
                onkeydown: on_strip_key,
                onpointerdown: move |evt: PointerEvent| {
                    // The strip's buttons are not handles.
                    if !floating || platform::on_a_button(&evt) {
                        return;
                    }
                    let at = evt.client_coordinates();
                    platform::capture_pointer(&evt);
                    drag.set(Some(Drag { pointer: (at.x, at.y), from: spot }));
                },
                onpointermove: move |evt: PointerEvent| {
                    let Some(d) = *drag.peek() else {
                        return;
                    };
                    let at = evt.client_coordinates();
                    let delta = (at.x - d.pointer.0, at.y - d.pointer.1);
                    on_action.call(StageAction::Place(place(delta, d.from)));
                },
                onpointerup: move |_| {
                    if drag.peek().is_some() {
                        drag.set(None);
                        on_action.call(StageAction::Keep);
                        platform::info(&format!(
                            "pharos: stage spot x={:.3} y={:.3}",
                            spot.x, spot.y
                        ));
                    }
                },
                onpointercancel: move |_| drag.set(None),
                if let Some(src) = image {
                    img { class: "pharos-stage-art", src: platform::art_src(&src), alt: "" }
                }
                div { class: "pharos-stage-text",
                    p { class: "pharos-stage-title", title: "{title}", "{title}" }
                    if let Some(message) = error {
                        p { class: "pharos-stage-error", role: "alert", "{message}" }
                    } else if let Some(seconds) = up_next_in {
                        p { class: "pharos-stage-next",
                            super::root_data::RootFlag { name: super::root_data::STAGE_NEXT }
                            span { role: "timer", "Next in {seconds} s" }
                            " · "
                            button {
                                class: "pharos-stage-next-cancel",
                                r#type: "button",
                                aria_label: "Cancel up next",
                                onclick: move |_| on_action.call(StageAction::Player(Control::CancelNext)),
                                "Cancel"
                            }
                        }
                    }
                }
                div { class: "pharos-stage-transport", role: "group", aria_label: "Transport",
                    button {
                        class: "pharos-stage-button",
                        r#type: "button",
                        aria_label: "Previous",
                        disabled: previous.is_none(),
                        onclick: move |_| {
                            if let Some(id) = previous {
                                on_action.call(StageAction::Player(Control::Play(id)));
                            }
                        },
                        Icon { path: ICON_PREVIOUS }
                    }
                    button {
                        class: "pharos-stage-button pharos-stage-play",
                        r#type: "button",
                        aria_label: label,
                        onclick: move |_| on_action.call(StageAction::Player(Control::TogglePlay)),
                        Icon { path: if media.paused { ICON_PLAY } else { ICON_PAUSE } }
                    }
                    button {
                        class: "pharos-stage-button",
                        r#type: "button",
                        aria_label: "Next",
                        disabled: next.is_none(),
                        onclick: move |_| {
                            if let Some(id) = next {
                                on_action.call(StageAction::Player(Control::Play(id)));
                            }
                        },
                        Icon { path: ICON_NEXT }
                    }
                }
                if let Some(q) = queue {
                    div { class: "pharos-stage-extra",
                        button {
                            id: STAGE_QUEUE_ID,
                            class: "pharos-stage-button pharos-stage-queue",
                            r#type: "button",
                            "data-key-action": "queue",
                            aria_label: queue_label(q.count),
                            title: "Show or hide what plays next",
                            aria_pressed: if q.open { "true" } else { "false" },
                            aria_controls: q.open.then_some(QUEUE_PANEL_ID),
                            onclick: move |_| on_action.call(StageAction::Queue),
                            Icon { path: ICON_QUEUE_NEXT }
                            if q.count > 0 {
                                span { class: "pharos-queue-count", aria_hidden: "true", "{q.count}" }
                            }
                        }
                    }
                }
                if pip {
                    div { class: "pharos-stage-extra",
                        button {
                            class: "pharos-stage-button",
                            r#type: "button",
                            aria_label: "Picture in picture",
                            title: "Picture in picture",
                            onclick: move |_| on_action.call(StageAction::Player(Control::PictureInPicture)),
                            Icon { path: ICON_PIP }
                        }
                    }
                }
                div { class: "pharos-stage-views", role: "group", aria_label: "Size",
                    button {
                        class: "pharos-stage-button",
                        r#type: "button",
                        id: STAGE_EXPAND_ID,
                        aria_label: "Expand",
                        "data-key-action": "full-player",
                        title: "Expand to the full screen",
                        onclick: move |_| on_action.call(StageAction::Show(View::Full)),
                        Icon { path: ICON_FULL }
                    }
                    if floating {
                        button {
                            class: "pharos-stage-button",
                            r#type: "button",
                            aria_label: "Mini bar",
                            "data-key-action": "player-size",
                            title: "Shrink to a bar along the bottom",
                            onclick: move |_| on_action.call(StageAction::Show(View::Mini)),
                            Icon { path: ICON_MINI }
                        }
                    } else {
                        button {
                            class: "pharos-stage-button",
                            r#type: "button",
                            aria_label: "Floating window",
                            "data-key-action": "player-size",
                            title: "Float in a window you can move",
                            onclick: move |_| on_action.call(StageAction::Show(View::Floating)),
                            Icon { path: ICON_FLOAT }
                        }
                    }
                    button {
                        class: "pharos-stage-button",
                        r#type: "button",
                        aria_label: "Close",
                        title: "Stop and close",
                        onclick: move |_| on_action.call(StageAction::Close),
                        Icon { path: ICON_CLOSE }
                    }
                }
            }
            // A click or tap seeks there (T038-306). Hidden from a screen
            // reader, which has the full player's seek slider.
            div {
                id: STAGE_PROGRESS_ID,
                class: "pharos-stage-progress",
                "data-measure": "true",
                aria_hidden: "true",
                onclick: move |evt: MouseEvent| {
                    let width = platform::element_width(STAGE_PROGRESS_ID);
                    if let Some(ms) = position_at(evt.element_coordinates().x, width, total) {
                        platform::info(&format!(
                            "pharos: stage progress seek from {} ms to {ms} ms",
                            media.position_ms
                        ));
                        on_action.call(StageAction::Player(Control::Seek(ms)));
                    }
                },
                span { style: "width: {played:.2}%" }
            }
        }
    }
}

/// Whether the bar for a waiting queue shows (B1540/V1541): nothing plays,
/// so no player holds the queue, and songs wait in it. A group picks what
/// plays, so its members get no bar.
pub fn idle_queue_shown(playing: Option<ItemRef>, in_group: bool, upcoming: usize) -> bool {
    playing.is_none() && !in_group && upcoming > 0
}

/// What the waiting-queue bar logs as it shows, hides or starts the queue.
pub fn idle_queue_line(event: &str, upcoming: usize) -> String {
    format!("pharos: idle queue event={event} upcoming={upcoming}")
}

/// The mini bar while songs wait and nothing plays (B1540/V1541): Play
/// starts the queue's first song, and the queue button opens the queue
/// beside it, as the compact player's does. Without it, songs added with
/// nothing playing had no way to start or be seen.
#[component]
pub fn IdleQueueBar() -> Element {
    let StageCtx(stage) = use_context::<StageCtx>();
    let queue = try_use_context::<QueueCtx>();
    let nav = try_use_context::<Nav>();
    let in_group = try_use_context::<Together>().is_some_and(|t| t.view.read().active);
    let own_dock = use_signal(|| false);
    let mut dock = try_use_context::<QueueDock>().map_or(own_dock, |d| d.0);
    let (Some(QueueCtx(mut queue)), Some(nav)) = (queue, nav) else {
        return rsx! {};
    };
    let upcoming = queue.read().upcoming().len();
    if !idle_queue_shown(stage.read().item, in_group, upcoming) {
        return rsx! {};
    }
    let start = move |id: ItemRef| {
        platform::info(&idle_queue_line("play", queue.peek().upcoming().len()));
        nav.0.call(Route::Watch(id));
    };
    let on_queue = EventHandler::new(move |action: QueueAction| {
        let play = match action {
            QueueAction::Play(key) => queue
                .peek()
                .upcoming()
                .iter()
                .find(|e| e.key == key)
                .map(|e| e.id),
            _ => None,
        };
        queue.write().apply(action, platform::now_ms().to_bits());
        platform::info(&format!(
            "pharos: queue action={} upcoming={} player=idle",
            action.label(),
            queue.peek().upcoming().len()
        ));
        if let Some(id) = play {
            start(id);
        } else if queue.peek().upcoming().is_empty() {
            // The bar goes with the last song, and the focus with it: it
            // moves to the page rather than falling to the body (B1540).
            platform::info(&idle_queue_line("emptied", 0));
            spawn(async move {
                platform::sleep_ms(0).await;
                // The area itself first, so a page with no control in it
                // (loading, or an empty home) still holds the focus.
                platform::focus_by_id(MAIN_ID);
                platform::focus_first_in(MAIN_ID);
            });
        }
    });
    let mut toggle = move || {
        let open = !*dock.peek();
        dock.set(open);
        super::listen::store_dock(open);
        platform::info(&idle_queue_line(
            if open { "queue_shown" } else { "queue_hidden" },
            queue.peek().upcoming().len(),
        ));
    };
    let first = queue.read().next();
    let waiting = match upcoming {
        1 => "1 song waiting".to_owned(),
        n => format!("{n} songs waiting"),
    };
    rsx! {
        div { class: "pharos-stage is-mini is-idle",
            div { class: "pharos-stage-bar", "data-view": "mini",
                div { class: STRIP_CLASS,
                    div { class: "pharos-stage-text",
                        p { class: "pharos-stage-title", "Queue" }
                        p { class: "pharos-stage-waiting", "{waiting}" }
                    }
                    div { class: "pharos-stage-transport", role: "group", aria_label: "Transport",
                        button {
                            class: "pharos-stage-button pharos-stage-play",
                            r#type: "button",
                            aria_label: "Play the queue",
                            title: "Play the queue",
                            "data-key-action": "play",
                            disabled: first.is_none(),
                            onclick: move |_| {
                                if let Some(id) = first {
                                    start(id);
                                }
                            },
                            Icon { path: ICON_PLAY }
                        }
                    }
                    div { class: "pharos-stage-extra",
                        button {
                            id: STAGE_QUEUE_ID,
                            class: "pharos-stage-button pharos-stage-queue",
                            r#type: "button",
                            "data-key-action": "queue",
                            aria_label: queue_label(upcoming),
                            title: "Show or hide what plays next",
                            aria_pressed: if dock() { "true" } else { "false" },
                            aria_controls: dock().then_some(QUEUE_PANEL_ID),
                            onclick: move |_| toggle(),
                            Icon { path: ICON_QUEUE_NEXT }
                            span { class: "pharos-queue-count", aria_hidden: "true", "{upcoming}" }
                        }
                    }
                }
            }
            if dock() {
                div {
                    class: "pharos-queue-dock",
                    "data-view": "mini",
                    "data-side": "right",
                    "data-edge": "top",
                    QueuePanel {
                        queue: queue.read().upcoming().to_vec(),
                        shuffled: queue.read().shuffled(),
                        on_queue,
                        on_escape: move |()| {
                            toggle();
                            platform::focus_by_id(STAGE_QUEUE_ID);
                        },
                    }
                }
            }
        }
    }
}

/// The queue button's name, with how many songs wait so a screen reader
/// hears the count the badge shows.
pub fn queue_label(count: usize) -> String {
    match count {
        0 => "Queue".to_owned(),
        1 => "Queue, 1 song".to_owned(),
        n => format!("Queue, {n} songs"),
    }
}

/// The compact player's progress line, which seeks on a click (T038-306).
const STAGE_PROGRESS_ID: &str = "pharos-stage-progress";
pub(super) const ICON_PLAY: &str = "M8 5v14l11-7L8 5Z";
pub(super) const ICON_PAUSE: &str = "M7 5h3.5v14H7zM13.5 5H17v14h-3.5z";
pub(super) const ICON_PREVIOUS: &str = "M6 6h2v12H6V6Zm3.5 6 8.5 6V6l-8.5 6Z";
pub(super) const ICON_NEXT: &str = "M16 6h2v12h-2V6ZM6 18l8.5-6L6 6v12Z";
/// Corners pointing out.
pub const ICON_FULL: &str =
    "M5 5h5v2H7v3H5V5Zm9 0h5v5h-2V7h-3V5ZM5 14h2v3h3v2H5v-5Zm12 3v-3h2v5h-5v-2h3Z";
/// A bar along the bottom of a window.
const ICON_MINI: &str = "M3 5h18v14H3V5Zm2 2v7h14V7H5Zm0 9v1h14v-1H5Z";
/// Close for a compact window whose player has not loaded, or failed to:
/// the stage bar that carries Close comes only with a loaded player.
#[component]
pub fn StageClose(item: ItemRef) -> Element {
    let StageCtx(mut stage) = use_context::<StageCtx>();
    rsx! {
        button {
            class: "pharos-stage-button pharos-stage-close",
            r#type: "button",
            aria_label: "Close",
            title: "Stop and close",
            onclick: move |_| {
                stage.write().close();
                platform::info(&format!(
                    "pharos: stage view=closed item={item} reason=close"
                ));
            },
            Icon { path: ICON_CLOSE }
        }
    }
}

/// A resize in progress: where the pointer and the window started.
#[derive(Debug, Clone, Copy)]
struct Resizing {
    pointer: (f64, f64),
    spot: Spot,
    grip: Grip,
    window: (f64, f64),
}

/// The floating window's resize handle, on the corner [`Grip::for_spot`]
/// picks. Drag it, or focus it and use the arrow keys. Shown for a video
/// only: a song's window is the strip alone.
#[component]
pub fn StageGrip() -> Element {
    let StageCtx(mut stage) = use_context::<StageCtx>();
    let mut resizing = use_signal(|| None::<Resizing>);
    // Mid-resize the grip stays on its corner, though the spot moves.
    let grip = resizing
        .read()
        .map_or_else(|| Grip::for_spot(stage.read().spot), |r| r.grip);
    let start = move |pointer: (f64, f64)| {
        let spot = stage.peek().spot;
        Resizing {
            pointer,
            spot,
            grip: Grip::for_spot(spot),
            window: platform::element_size(STAGE_ID),
        }
    };
    let to = move |r: Resizing, delta: (f64, f64)| {
        resized(r.spot, r.grip, delta, platform::viewport(), r.window)
    };
    let log = move || {
        let s = stage.peek();
        platform::info(&format!(
            "pharos: stage resize width={:.0} x={:.3} y={:.3}",
            s.width.unwrap_or_default(),
            s.spot.x,
            s.spot.y
        ));
    };
    rsx! {
        button {
            class: "pharos-stage-grip",
            r#type: "button",
            "data-grip": grip.label(),
            aria_label: "Resize the player with the arrow keys",
            title: "Drag to resize",
            onkeydown: move |evt: KeyboardEvent| {
                // Every arrow changes the width by one step; up and down
                // move the handle by the height that step gives.
                let rise = KEY_STEP_PX * VIDEO_ASPECT;
                let delta = match evt.key() {
                    Key::Named(NamedKey::ArrowLeft) => (-KEY_STEP_PX, 0.0),
                    Key::Named(NamedKey::ArrowRight) => (KEY_STEP_PX, 0.0),
                    Key::Named(NamedKey::ArrowUp) => (0.0, -rise),
                    Key::Named(NamedKey::ArrowDown) => (0.0, rise),
                    _ => return,
                };
                evt.prevent_default();
                let r = to(start((0.0, 0.0)), delta);
                stage.write().resize(r);
                stage.peek().keep_size();
                log();
            },
            onpointerdown: move |evt: PointerEvent| {
                let at = evt.client_coordinates();
                platform::capture_pointer(&evt);
                resizing.set(Some(start((at.x, at.y))));
            },
            onpointermove: move |evt: PointerEvent| {
                let Some(r) = *resizing.peek() else {
                    return;
                };
                let at = evt.client_coordinates();
                stage.write().resize(to(r, (at.x - r.pointer.0, at.y - r.pointer.1)));
            },
            onpointerup: move |_| {
                if resizing.peek().is_some() {
                    resizing.set(None);
                    stage.peek().keep_size();
                    log();
                }
            },
            onpointercancel: move |_| {
                if resizing.peek().is_some() {
                    resizing.set(None);
                    stage.peek().keep_size();
                }
            },
        }
    }
}

const ICON_CLOSE: &str = "M19 6.4 17.6 5 12 10.6 6.4 5 5 6.4 10.6 12 5 17.6 6.4 19 12 13.4 17.6 19 19 17.6 13.4 12 19 6.4Z";

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]
    use super::*;
    use crate::native::queue::{Queue, Track};

    /// The waiting-queue bar's HTML with `songs` queued and `playing` on the
    /// player.
    fn idle_bar(songs: u64, playing: Option<ItemRef>) -> String {
        #[derive(Props, Clone, PartialEq)]
        struct Setup {
            songs: u64,
            playing: Option<ItemRef>,
        }
        #[allow(non_snake_case)]
        fn Root(p: Setup) -> Element {
            let mut queue = Queue::default();
            queue.add(
                (1..=p.songs)
                    .map(|n| Track {
                        id: ItemRef::Real(n),
                        name: format!("Song {n}"),
                        runtime_ms: 1_000,
                    })
                    .collect(),
            );
            use_context_provider(|| QueueCtx(Signal::new(queue)));
            use_context_provider(|| {
                StageCtx(Signal::new(Stage {
                    item: p.playing,
                    ..Stage::default()
                }))
            });
            use_context_provider(|| Nav(EventHandler::new(|_: Route| {})));
            rsx! { IdleQueueBar {} }
        }
        let mut dom = VirtualDom::new_with_props(Root, Setup { songs, playing });
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    #[test]
    fn queued_songs_with_nothing_playing_get_a_bar_to_start_and_see_them() {
        let html = idle_bar(2, None);
        assert!(html.contains("aria-label=\"Play the queue\""), "{html}");
        assert!(html.contains("2 songs waiting"), "{html}");
        assert!(html.contains("aria-label=\"Queue, 2 songs\""), "{html}");
        assert!(html.contains("is-mini"), "{html}");
    }

    #[test]
    fn no_waiting_queue_bar_while_something_plays_or_the_queue_is_empty() {
        assert!(!idle_bar(2, Some(ItemRef::Real(9))).contains("pharos-stage"));
        assert!(!idle_bar(0, None).contains("pharos-stage"));
    }

    #[test]
    fn a_group_gets_no_waiting_queue_bar() {
        assert!(idle_queue_shown(None, false, 1));
        assert!(!idle_queue_shown(None, true, 1));
        assert!(!idle_queue_shown(Some(ItemRef::Real(1)), false, 1));
        assert!(!idle_queue_shown(None, false, 0));
    }

    const VIEWPORT: (f64, f64) = (1000.0, 800.0);
    const WINDOW: (f64, f64) = (320.0, 220.0);

    #[test]
    fn the_grip_sits_on_the_top_corner_away_from_the_nearest_edge() {
        assert_eq!(Grip::for_spot(Spot::default()).label(), "top-left");
        assert_eq!(Grip::for_spot(Spot { x: 0.2, y: 0.9 }).label(), "top-right");
    }

    #[test]
    fn a_resize_keeps_the_opposite_corner_in_place() {
        for spot in [
            Spot::default(),
            Spot { x: 0.0, y: 1.0 },
            Spot { x: 0.3, y: 0.7 },
        ] {
            let grip = Grip::for_spot(spot);
            let out = |v: f64, toward_start: bool| if toward_start { -v } else { v };
            let delta = (out(80.0, grip.left), 0.0);
            let r = resized(spot, grip, delta, VIEWPORT, WINDOW);
            assert!((r.width - 400.0).abs() < 1e-9, "{r:?}");
            let height = WINDOW.1 + 80.0 * VIDEO_ASPECT;
            let (x0, y0) = spot.origin(VIEWPORT, WINDOW);
            let (x1, y1) = r.spot.origin(VIEWPORT, (r.width, height));
            let far = |a: f64, size: f64, at_start: bool| if at_start { a + size } else { a };
            assert!(
                (far(x0, WINDOW.0, grip.left) - far(x1, r.width, grip.left)).abs() < 1e-6,
                "{spot:?} x"
            );
            assert!(
                (far(y0, WINDOW.1, true) - far(y1, height, true)).abs() < 1e-6,
                "{spot:?} y"
            );
        }
    }

    #[test]
    fn a_vertical_drag_resizes_through_the_aspect() {
        let grip = Grip::for_spot(Spot::default());
        let r = resized(Spot::default(), grip, (0.0, -90.0), VIEWPORT, WINDOW);
        assert!((r.width - 480.0).abs() < 1e-9, "{r:?}");
    }

    #[test]
    fn a_resize_stays_between_the_minimum_and_the_viewport() {
        let grip = Grip::for_spot(Spot::default());
        let small = resized(Spot::default(), grip, (5000.0, 0.0), VIEWPORT, WINDOW);
        assert!((small.width - MIN_WIDTH_PX).abs() < 1e-9, "{small:?}");
        let big = resized(Spot::default(), grip, (-5000.0, 0.0), VIEWPORT, WINDOW);
        assert!((big.width - VIEWPORT.0).abs() < 1e-9, "{big:?}");
        // On a wide, short viewport the height reaches it first.
        let short = (1600.0, 500.0);
        let big = resized(Spot::default(), grip, (-5000.0, 0.0), short, WINDOW);
        let height = WINDOW.1 + (big.width - WINDOW.0) * VIDEO_ASPECT;
        assert!((height - short.1).abs() < 1e-6, "{big:?}");
    }

    #[test]
    fn a_stored_width_below_the_minimum_or_garbage_is_dropped() {
        assert_eq!(decode_width("480"), Some(480.0));
        assert_eq!(decode_width("12"), None);
        assert_eq!(decode_width("NaN"), None);
        assert_eq!(decode_width("wide"), None);
    }

    #[test]
    fn the_default_spot_is_the_bottom_right_corner() {
        assert_eq!(Spot::default().origin(VIEWPORT, WINDOW), (680.0, 580.0));
    }

    #[test]
    fn a_drag_moves_the_window_by_the_pointer() {
        let spot = Spot { x: 0.5, y: 0.5 }.moved((-100.0, 50.0), VIEWPORT, WINDOW);
        let (x, y) = spot.origin(VIEWPORT, WINDOW);
        assert!((x - 240.0).abs() < 1e-9, "{x}");
        assert!((y - 340.0).abs() < 1e-9, "{y}");
    }

    #[test]
    fn a_drag_past_an_edge_stops_at_it() {
        let spot = Spot::default().moved((5000.0, -5000.0), VIEWPORT, WINDOW);
        assert_eq!(spot, Spot { x: 1.0, y: 0.0 });
    }

    #[test]
    fn a_smaller_viewport_keeps_the_window_wholly_in_view() {
        for x in [0.0, 0.3, 1.0] {
            for y in [0.0, 0.6, 1.0] {
                let (ox, oy) = Spot { x, y }.origin((400.0, 600.0), WINDOW);
                assert!(ox >= 0.0 && ox + WINDOW.0 <= 400.0, "x {ox}");
                assert!(oy >= 0.0 && oy + WINDOW.1 <= 600.0, "y {oy}");
            }
        }
    }

    #[test]
    fn a_window_bigger_than_the_viewport_pins_to_the_top_left() {
        let spot = Spot::at((50.0, 50.0), (300.0, 200.0), WINDOW);
        assert_eq!(spot.origin((300.0, 200.0), WINDOW), (0.0, 0.0));
    }

    #[test]
    fn a_stored_spot_round_trips_and_bad_ones_are_dropped() {
        let spot = Spot { x: 0.25, y: 0.75 };
        assert_eq!(Spot::decode(&spot.encode()), Some(spot));
        assert_eq!(Spot::decode("2,-1"), Some(Spot { x: 1.0, y: 0.0 }));
        assert_eq!(Spot::decode("nope"), None);
        assert_eq!(Spot::decode("NaN,0.5"), Some(Spot { x: 0.0, y: 0.5 }));
    }

    fn playing_full(id: u64) -> Stage {
        let mut stage = Stage::default();
        stage.follow(&Route::Watch(ItemRef::Real(id)));
        stage
    }

    /// A started, C chosen, then A again before C's start reached the
    /// queue: the new A play has not been heard, so it is not yet the
    /// queue's started item even though A is on the stage (CR #1618).
    #[test]
    fn a_play_counts_as_started_only_once_the_queue_heard_it() {
        let a = ItemRef::Real(1);
        let mut stage = playing_full(1);
        assert_eq!(stage.started_item(false), None, "not heard yet");
        stage.queue_heard(stage.play);
        assert_eq!(stage.started_item(false), Some(a));
        assert_eq!(stage.started_item(true), None, "the video queue's own");
        stage.follow(&Route::Watch(ItemRef::Real(3)));
        stage.follow(&Route::Watch(a));
        assert_eq!(stage.item, Some(a));
        assert_eq!(stage.started_item(false), None, "the new A play is loading");
        // A video's play takes from the video queue as it mounts (CR #1618).
        stage.video_queue_heard(stage.play);
        assert_eq!(stage.started_item(true), Some(a));
    }

    #[test]
    fn the_watch_route_shows_its_item_full() {
        let stage = playing_full(7);
        assert_eq!(stage.item, Some(ItemRef::Real(7)));
        assert_eq!(stage.view, View::Full);
    }

    #[test]
    fn leaving_the_watch_route_shrinks_the_player_to_the_compact_view() {
        let mut stage = playing_full(7);
        assert_eq!(stage.follow(&Route::Home), Some(View::Floating));
        assert_eq!(stage.item, Some(ItemRef::Real(7)));
        stage.show(View::Mini);
        stage.follow(&Route::Watch(ItemRef::Real(7)));
        assert_eq!(stage.follow(&Route::Find), Some(View::Mini));
    }

    #[test]
    fn going_to_manage_keeps_the_player_compact() {
        // Manage is a screen of this app now (B921), not another app.
        let mut stage = playing_full(7);
        assert_eq!(stage.follow(&Route::Manage), Some(stage.compact));
        assert_eq!(stage.item, Some(ItemRef::Real(7)));
    }

    #[test]
    fn a_route_change_with_nothing_playing_changes_nothing() {
        let mut stage = Stage::default();
        assert_eq!(stage.follow(&Route::Home), None);
        assert_eq!(stage, Stage::default());
    }

    #[test]
    fn signing_in_again_on_the_watch_route_puts_its_item_back() {
        let mut stage = playing_full(7);
        stage.close();
        assert_eq!(
            stage.resume(&Route::Watch(ItemRef::Real(7))),
            Some(View::Full)
        );
        assert_eq!(stage.item, Some(ItemRef::Real(7)));
        assert_eq!(
            stage.resume(&Route::Watch(ItemRef::Real(8))),
            None,
            "one on stage stays"
        );
        stage.close();
        assert_eq!(stage.resume(&Route::Home), None);
        assert_eq!(stage.item, None);
    }

    #[test]
    fn a_compact_player_takes_a_watch_navigation_in_place() {
        let mut stage = playing_full(7);
        stage.follow(&Route::Home);
        assert!(stage.takes(&Route::Watch(ItemRef::Real(8)), true));
        assert_eq!(stage.item, Some(ItemRef::Real(8)));
        assert_eq!(stage.view, View::Floating);
        assert!(!stage.takes(&Route::Home, true));
    }

    /// A video playing in the bar after Esc or a route change.
    fn video_in_bar(id: u64) -> Stage {
        let mut stage = playing_full(id);
        assert!(!stage.mounted(true));
        stage.show(View::Mini);
        stage.follow(&Route::Home);
        stage
    }

    #[test]
    fn only_a_remote_driven_shell_stops_a_video_leaving_its_full_view() {
        let mut tv = playing_full(7);
        tv.mounted(true);
        tv.follow_in(&Route::Home, true);
        assert!(tv.item.is_none(), "the TV stops it");
        let mut phone = playing_full(7);
        phone.mounted(true);
        phone.follow_in(&Route::Home, false);
        assert_eq!(phone.item, Some(ItemRef::Real(7)));
        assert_eq!(
            phone.view, phone.compact,
            "the phone keeps the compact player"
        );
    }

    #[test]
    fn start_over_on_the_playing_item_makes_a_new_play_and_on_another_does_nothing() {
        let mut stage = playing_full(7);
        let key = stage.key();
        stage.start_over(ItemRef::Real(8));
        assert_eq!(stage.key(), key);
        stage.start_over(ItemRef::Real(7));
        assert_ne!(stage.key(), key, "the player mounts again");
        assert_eq!(stage.item, Some(ItemRef::Real(7)));
    }

    #[test]
    fn resuming_the_video_in_the_bar_lets_the_watch_route_open_it_full() {
        let mut stage = video_in_bar(7);
        assert!(!stage.takes(&Route::Watch(ItemRef::Real(7)), true));
        stage.follow(&Route::Watch(ItemRef::Real(7)));
        assert_eq!(stage.view, View::Full);
        assert_eq!(stage.play, 1, "the same play, not a restart");
    }

    #[test]
    fn a_new_video_started_over_the_bar_opens_full_once_it_mounts() {
        let mut stage = video_in_bar(7);
        assert!(stage.takes(&Route::Watch(ItemRef::Real(8)), true));
        assert_eq!(stage.view, View::Mini);
        assert!(stage.mounted(true));
        assert_eq!(stage.view, View::Full);
        assert!(!stage.lift);
    }

    #[test]
    fn leaving_the_page_before_a_started_video_mounts_keeps_the_bar() {
        let mut stage = video_in_bar(7);
        assert!(stage.takes(&Route::Watch(ItemRef::Real(8)), true));
        let Some((mut next, view)) = stage.routed(&Route::Find) else {
            panic!("the cleared lift is a change the route effect keeps");
        };
        assert_eq!(view, None, "the view itself does not change");
        assert!(!next.mounted(true));
        assert_eq!(next.view, View::Mini);
    }

    #[test]
    fn a_video_started_over_a_song_in_the_bar_opens_full() {
        let mut stage = playing_full(7);
        assert!(!stage.mounted(false));
        stage.show(View::Mini);
        stage.follow(&Route::Home);
        assert!(stage.takes(&Route::Watch(ItemRef::Real(8)), true));
        assert!(stage.mounted(true));
        assert_eq!(stage.view, View::Full);
    }

    #[test]
    fn a_song_started_over_the_bar_keeps_the_bar() {
        let mut stage = video_in_bar(7);
        assert!(stage.takes(&Route::Watch(ItemRef::Real(8)), true));
        assert!(!stage.mounted(false));
        assert_eq!(stage.view, View::Mini);
    }

    #[test]
    fn the_queue_moving_on_in_the_bar_keeps_the_bar() {
        let mut stage = video_in_bar(7);
        assert!(stage.takes(&Route::Watch(ItemRef::Real(8)), false));
        assert!(!stage.mounted(true));
        assert_eq!(stage.view, View::Mini);
    }

    #[test]
    fn a_full_or_empty_stage_lets_a_watch_navigation_through() {
        let mut stage = playing_full(7);
        assert!(!stage.takes(&Route::Watch(ItemRef::Real(8)), true));
        stage.close();
        assert!(!stage.takes(&Route::Watch(ItemRef::Real(8)), true));
        assert_eq!(stage.item, None);
    }

    #[test]
    fn a_song_handing_over_stays_until_the_next_is_ready() {
        let mut stage = playing_full(7);
        let first = stage.key();
        stage.hand_off(ItemRef::Real(7), 0);
        assert_eq!(stage.outgoing(), None, "nothing has taken over yet");
        stage.follow(&Route::Watch(ItemRef::Real(8)));
        assert_eq!(
            stage.outgoing().map(|(h, key)| (h.from, key)),
            first.map(|key| (ItemRef::Real(7), key)),
            "7 hands over"
        );
        assert_ne!(stage.key(), stage.outgoing().map(|(_, k)| k));
        stage.ready(stage.play);
        assert_eq!(stage.handoff, None, "a cut drops it once 8 is ready");
    }

    #[test]
    fn a_crossfading_song_stays_until_it_has_faded() {
        let mut stage = playing_full(7);
        stage.hand_off(ItemRef::Real(7), 4000);
        stage.follow(&Route::Watch(ItemRef::Real(8)));
        let Some(from_play) = stage.outgoing().map(|(h, _)| h.from_play) else {
            panic!("7 hands over to 8");
        };
        stage.ready(stage.play.wrapping_sub(1));
        assert!(
            !stage.handoff.is_some_and(|h| h.ready),
            "an older play is not ready"
        );
        stage.ready(stage.play);
        assert!(stage.outgoing().is_some_and(|(h, _)| h.ready));
        stage.faded(from_play);
        assert_eq!(stage.handoff, None);
    }

    // ADR 0161 / V1544: the song mounted ahead keeps its player, under the
    // same key, as it becomes the playing one.
    #[test]
    fn a_song_mounted_ahead_becomes_the_playing_one_under_its_key() {
        let mut stage = playing_full(7);
        assert!(stage.prepare(ItemRef::Real(7), ItemRef::Real(8)));
        let (next, key) = stage.upcoming().expect("8 is mounted ahead");
        assert_eq!(next.id, ItemRef::Real(8));
        assert_ne!(stage.key(), Some(key.clone()), "two players, two keys");
        stage.next_negotiated(next.play);
        stage.hand_off(ItemRef::Real(7), 0);
        stage.follow(&Route::Watch(ItemRef::Real(8)));
        assert_eq!(stage.key(), Some(key), "the loaded player carries on");
        assert_eq!(stage.upcoming(), None);
        assert_eq!(
            stage.handoff, None,
            "a negotiated song is ready at once: the ended one goes"
        );
    }

    #[test]
    fn a_song_mounted_ahead_still_negotiating_waits_like_a_cut() {
        let mut stage = playing_full(7);
        stage.prepare(ItemRef::Real(7), ItemRef::Real(8));
        let key = stage.upcoming().map(|(_, k)| k);
        stage.hand_off(ItemRef::Real(7), 0);
        stage.follow(&Route::Watch(ItemRef::Real(8)));
        assert_eq!(stage.key(), key);
        assert!(
            stage.outgoing().is_some_and(|(h, _)| !h.ready),
            "7 shows until 8 is negotiated"
        );
        stage.ready(stage.play);
        assert_eq!(stage.handoff, None);
    }

    #[test]
    fn another_song_or_a_close_drops_the_song_mounted_ahead() {
        let mut stage = playing_full(7);
        stage.prepare(ItemRef::Real(7), ItemRef::Real(8));
        let ahead = stage.upcoming().map(|(_, k)| k);
        stage.follow(&Route::Watch(ItemRef::Real(9)));
        assert_eq!(stage.upcoming(), None, "the listener picked another");
        assert_ne!(stage.key(), ahead, "9 is a player of its own");
        stage.prepare(ItemRef::Real(9), ItemRef::Real(10));
        stage.close();
        assert_eq!(stage.upcoming(), None);
        let mut stage = playing_full(7);
        stage.prepare(ItemRef::Real(7), ItemRef::Real(8));
        stage.start_over(ItemRef::Real(7));
        assert_eq!(stage.upcoming(), None, "a start over plays 7 again");
    }

    #[test]
    fn only_the_playing_song_mounts_another_ahead_and_only_once() {
        let mut stage = playing_full(7);
        assert!(
            !stage.prepare(ItemRef::Real(9), ItemRef::Real(8)),
            "9 is not playing"
        );
        assert!(
            !stage.prepare(ItemRef::Real(7), ItemRef::Real(7)),
            "a repeat plays in place"
        );
        stage.hand_off(ItemRef::Real(7), 0);
        assert!(
            !stage.prepare(ItemRef::Real(7), ItemRef::Real(8)),
            "already handing over"
        );
        let mut stage = playing_full(7);
        stage.prepare(ItemRef::Real(7), ItemRef::Real(8));
        stage.next_negotiated(stage.play.wrapping_add(1));
        let first = stage.upcoming();
        assert!(stage.prepare(ItemRef::Real(7), ItemRef::Real(8)));
        assert_eq!(stage.upcoming(), first, "asking again keeps it, negotiated");
        stage.prepare(ItemRef::Real(7), ItemRef::Real(9));
        assert!(
            stage
                .upcoming()
                .is_some_and(|(n, _)| n.id == ItemRef::Real(9) && !n.negotiated),
            "the queue changed: 9 replaces 8"
        );
        assert_eq!(stage.drop_next(), Some(ItemRef::Real(9)));
        assert_eq!(stage.drop_next(), None);
    }

    #[test]
    fn a_handoff_to_the_same_item_or_a_close_is_dropped() {
        let mut stage = playing_full(7);
        stage.hand_off(ItemRef::Real(7), 0);
        stage.follow(&Route::Watch(ItemRef::Real(7)));
        assert_eq!(stage.handoff, None);
        stage.hand_off(ItemRef::Real(9), 0);
        assert_eq!(stage.handoff, None, "9 is not playing");
        stage.hand_off(ItemRef::Real(7), 0);
        stage.follow(&Route::Watch(ItemRef::Real(8)));
        stage.close();
        assert_eq!(stage.outgoing(), None);
    }

    #[test]
    fn an_item_that_comes_round_again_is_a_new_play() {
        let mut stage = playing_full(7);
        let first = stage.key();
        stage.follow(&Route::Watch(ItemRef::Real(8)));
        stage.follow(&Route::Watch(ItemRef::Real(7)));
        assert_ne!(stage.key(), first);
        let again = stage.key();
        stage.follow(&Route::Watch(ItemRef::Real(7)));
        assert_eq!(stage.key(), again, "the same route mounts nothing new");
    }

    /// 038 FR-406, V1222: the compact player's Up next is one line in its
    /// bar, with Cancel. Disarm check: without the line this fails.
    #[test]
    fn the_compact_bar_counts_down_to_the_next_video_in_one_line() {
        let mut dom = VirtualDom::new_with_props(
            move |()| {
                use_context_provider(|| StageCtx(Signal::new(Stage::default())));
                rsx! {
                    StageBar {
                        view: View::Floating,
                        title: "An episode".to_owned(),
                        image: None,
                        media: MediaState::default(),
                        runtime_ms: 1_320_000,
                        pip: false,
                        previous: None,
                        next: None,
                        error: None,
                        on_action: |_| {},
                        up_next_in: Some(12),
                    }
                }
            },
            (),
        );
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains("Next in 12 s"), "{html}");
        assert!(html.contains("Cancel"), "{html}");
        assert!(!bar(None).contains("pharos-stage-next"));
    }

    fn bar(queue: Option<QueueButton>) -> String {
        let mut dom = VirtualDom::new_with_props(
            move |()| {
                use_context_provider(|| StageCtx(Signal::new(Stage::default())));
                rsx! {
                    StageBar {
                        view: View::Mini,
                        title: "Teardrop".to_owned(),
                        image: None,
                        media: MediaState::default(),
                        runtime_ms: 330_000,
                        pip: false,
                        previous: None,
                        next: None,
                        error: None,
                        on_action: |_| {},
                        queue,
                    }
                }
            },
            (),
        );
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    /// T038-306: the compact player's progress line is a seek target: it
    /// has an id to measure, and its fill lets the pointer through so the
    /// click lands on the line and its offset is the line's.
    #[test]
    fn the_small_players_progress_line_is_a_seek_target() {
        let html = bar(None);
        assert!(html.contains(r#"id="pharos-stage-progress""#), "{html}");
        let sheet = include_str!("../../assets/pharos.css");
        let fill = sheet
            .split("\n.pharos-stage-progress span {")
            .nth(1)
            .and_then(|r| r.split('}').next())
            .unwrap_or_default();
        assert!(fill.contains("pointer-events: none;"), "{fill}");
    }

    /// B1346/V1317: the room kept above the mini bar works on the page's
    /// root, where `--px-gutter` is not set: the scroll padding carries a
    /// fallback (without one the calc() is invalid and computes to `auto`,
    /// so a focused tile scrolls in under the bar), and the A to Z rail
    /// keeps clear of the bar too.
    #[test]
    fn a_tile_scrolled_into_view_stops_above_the_mini_bar() {
        let sheet = include_str!("../../assets/pharos.css");
        let rule = |selector: &str| {
            sheet
                .split(&format!("\n{selector} {{"))
                .nth(1)
                .and_then(|r| r.split('}').next())
                .unwrap_or_default()
                .to_owned()
        };
        let root = rule(":root[data-stage=\"mini\"]");
        assert!(
            root.contains("scroll-padding-bottom: calc(var(--px-gutter, 1.5rem) + 4rem);"),
            "{root}"
        );
        let rail = rule(":root[data-stage=\"mini\"] .pharos-letters");
        assert!(
            rail.contains("top: calc((100% - var(--pharos-mini-h)) / 2);"),
            "{rail}"
        );
        assert!(
            rail.contains("height: min(calc(100vh - 6rem - var(--pharos-mini-h)), 36rem);"),
            "{rail}"
        );
        // The bar's height, taller while it counts down to the next video.
        assert!(
            rule(":root[data-stage=\"mini\"] body").contains("--pharos-mini-h: 4rem;"),
            "{sheet}"
        );
        assert!(
            rule(":root[data-stage=\"mini\"][data-stage-next] body")
                .contains("--pharos-mini-h: 4.75rem;"),
            "the countdown's taller bar"
        );
        // A phone anchors the rail to the foot, so the centred `top` must go.
        let phone = rule("  :root[data-stage=\"mini\"] .pharos-letters");
        assert!(phone.contains("top: auto;"), "{phone}");
        assert!(
            phone.contains("bottom: calc(var(--pharos-mini-h) + 0.75rem);"),
            "{phone}"
        );
        assert!(
            phone.contains("height: min(calc(100dvh - 15rem - var(--pharos-mini-h)), 36rem);"),
            "{phone}"
        );
    }

    /// B900/V852: music's mini bar has a queue button that counts what
    /// waits and says whether the docked queue is open; a video's has none.
    #[test]
    fn the_mini_bar_offers_the_queue_for_music_only() {
        assert!(!bar(None).contains("pharos-stage-queue"));
        let closed = bar(Some(QueueButton {
            count: 3,
            open: false,
        }));
        assert!(
            closed.contains(r#"aria-label="Queue, 3 songs""#),
            "{closed}"
        );
        assert!(closed.contains(r#"aria-pressed="false""#), "{closed}");
        assert!(
            !closed.contains("aria-controls"),
            "no panel to point at: {closed}"
        );
        let open = bar(Some(QueueButton {
            count: 0,
            open: true,
        }));
        assert!(open.contains(r#"aria-label="Queue""#), "{open}");
        assert!(open.contains(r#"aria-controls="pharos-queue""#), "{open}");
        assert!(
            !open.contains("pharos-queue-count"),
            "no badge for none: {open}"
        );
    }

    /// B1031/V990: the focus a TV's compact player hands over lands on the
    /// stage bar's Expand button, which opens the full player.
    #[test]
    fn the_stage_bar_names_its_expand_button() {
        let html = bar(None);
        let id = format!(r#"id="{STAGE_EXPAND_ID}""#);
        let named = html.split('<').any(|tag| {
            tag.starts_with("button") && tag.contains(r#"aria-label="Expand""#) && tag.contains(&id)
        });
        assert!(named, "{html}");
    }

    /// B1031/V990: on a TV the floating strip is no focus stop, so its
    /// arrows move the focus between the bar's buttons, not the window.
    #[test]
    fn a_remote_never_moves_the_floating_window() {
        assert!(strip_movable(true, false), "a keyboard still moves it");
        assert!(!strip_movable(true, true));
        assert!(!strip_movable(false, false));
        assert!(!strip_movable(false, true));
    }

    /// B1031/V990: a TV's floating window has no resize grip to trap the
    /// D-pad; a keyboard's and a pointer's keep theirs.
    #[test]
    fn only_a_keyboard_or_pointer_gets_the_resize_grip() {
        assert_eq!(grip_shown(true), !remote_focus());
        assert!(!grip_shown(false));
    }

    #[test]
    fn the_queue_button_names_its_count() {
        assert_eq!(queue_label(0), "Queue");
        assert_eq!(queue_label(1), "Queue, 1 song");
        assert_eq!(queue_label(12), "Queue, 12 songs");
    }

    #[test]
    fn the_docked_queue_logs_its_state_the_view_and_the_count() {
        assert_eq!(
            dock_line(true, View::Mini, 4),
            "pharos: stage queue shown=true view=mini upcoming=4"
        );
        assert_eq!(
            dock_line(false, View::Floating, 0),
            "pharos: stage queue shown=false view=floating upcoming=0"
        );
    }
}
