//! A tile's menu (spec 051 FR-402): Remove from Continue watching or
//! listening, Mark watched or unwatched, Play next, Add to queue and
//! Favourite. Opened by a mouse's right click and by the Menu key on a
//! keyboard or remote. A tap still opens the title page and a hold still
//! plays (B1340), and the tile shows nothing that hints at the menu: on
//! touch it is reached from the title page (FR-403, the spec's default).
//!
//! Each action logs one `ui_action=tile_menu.<action>` line with the tile's
//! kind and rail, the signal the spec names for the menu.

use dioxus::core::spawn_forever;
use dioxus::prelude::*;
use pharos_client::api::{Item, ItemKind, ItemRef};

use super::app::{call, Ctx, Flash};
use super::browse::{list_all, INDEX_ORDER};
use super::group_app::Together;
use super::platform;
use super::queue::{video_kind, QueueCtx, Track, VideoQueueCtx};
use super::views::{offline_shown, MarkFavorite, MarkPlayed, RemoveResume, ResumeRemoval};

/// Which rail a tile sits on, for its menu's Remove and its log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TileRail {
    ContinueWatching,
    ContinueListening,
    NextUp,
    /// A library's newest items on the home page.
    Latest,
    /// Anywhere else: a library's grid, search, a person's page.
    #[default]
    Other,
}

impl TileRail {
    /// Stable strings: the log line is queried by them.
    pub fn label(self) -> &'static str {
        match self {
            Self::ContinueWatching => "continue_watching",
            Self::ContinueListening => "continue_listening",
            Self::NextUp => "next_up",
            Self::Latest => "latest",
            Self::Other => "other",
        }
    }

    fn resumes(self) -> bool {
        matches!(self, Self::ContinueWatching | Self::ContinueListening)
    }
}

/// One entry in a tile's menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    RemoveResume,
    MarkPlayed,
    MarkUnplayed,
    PlayNext,
    AddToQueue,
    /// 051 FR-404.
    AddToPlaylist,
    Favourite,
    Unfavourite,
}

impl MenuAction {
    /// The `ui_action` suffix: stable strings, as the logs are queried.
    pub fn label(self) -> &'static str {
        match self {
            Self::RemoveResume => "remove_resume",
            Self::MarkPlayed => "mark_played",
            Self::MarkUnplayed => "mark_unplayed",
            Self::PlayNext => "play_next",
            Self::AddToQueue => "add_to_queue",
            Self::AddToPlaylist => "add_to_playlist",
            Self::Favourite => "favourite",
            Self::Unfavourite => "unfavourite",
        }
    }

    /// What the entry says for `kind` on `rail`.
    pub fn text(self, kind: ItemKind, rail: TileRail) -> &'static str {
        let (done, undone) = match kind {
            ItemKind::Audio | ItemKind::Album => ("Mark played", "Mark unplayed"),
            ItemKind::Book => ("Mark read", "Mark unread"),
            _ => ("Mark watched", "Mark unwatched"),
        };
        match self {
            Self::RemoveResume if rail == TileRail::ContinueListening => {
                "Remove from Continue listening"
            }
            Self::RemoveResume => "Remove from Continue watching",
            Self::MarkPlayed => done,
            Self::MarkUnplayed => undone,
            Self::PlayNext => "Play next",
            Self::AddToQueue => "Add to queue",
            Self::AddToPlaylist => "Add to playlist",
            Self::Favourite => "Favourite",
            Self::Unfavourite => "Remove from favourites",
        }
    }
}

/// Which queues the menu may add to: the video one is not offered in a
/// group, which picks what plays (V853).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Queues {
    pub video: bool,
    pub music: bool,
    /// The app root draws the Add to playlist dialog.
    pub playlists: bool,
}

/// What `item`'s menu offers on `rail`, in order.
pub fn actions(item: &Item, rail: TileRail, queues: Queues) -> Vec<MenuAction> {
    let mut out = Vec::new();
    if rail.resumes() && item.position_ms > 0 && item.kind.playable() {
        out.push(MenuAction::RemoveResume);
    }
    let markable = matches!(
        item.kind,
        ItemKind::Movie
            | ItemKind::Episode
            | ItemKind::Series
            | ItemKind::Season
            | ItemKind::Audio
            | ItemKind::Album
    );
    if markable {
        out.push(if item.played {
            MenuAction::MarkUnplayed
        } else {
            MenuAction::MarkPlayed
        });
    }
    let queued = (video_kind(item.kind) && queues.video)
        || (matches!(item.kind, ItemKind::Audio | ItemKind::Album) && queues.music);
    if queued {
        out.push(MenuAction::PlayNext);
        out.push(MenuAction::AddToQueue);
    }
    if queues.playlists && super::playlists::listable(item.kind) {
        out.push(MenuAction::AddToPlaylist);
    }
    // A box set's id names no folder the server can mark (CR), so it has no
    // Favourite entry either.
    let favourable = !matches!(
        item.kind,
        ItemKind::Library
            | ItemKind::Person
            | ItemKind::Channel
            | ItemKind::Collection
            | ItemKind::Other
    );
    if favourable {
        out.push(if item.favorite {
            MenuAction::Unfavourite
        } else {
            MenuAction::Favourite
        });
    }
    out
}

/// The line each menu action logs (051 G4 signal).
pub fn action_line(action: MenuAction, item: &Item, rail: TileRail, opened_by: &str) -> String {
    format!(
        "pharos: ui_action=tile_menu.{} item={} kind={:?} rail={} opened_by={opened_by}",
        action.label(),
        item.id,
        item.kind,
        rail.label()
    )
}

/// The id of a tile's first menu entry, focused when the menu opens.
fn first_id(item: ItemRef, rail: TileRail) -> String {
    format!("pharos-tile-menu-{}-{item}", rail.label())
}

/// The id a tile carries, so focus returns to it when its menu closes.
pub fn tile_id(item: ItemRef, rail: TileRail) -> String {
    format!("pharos-tile-{}-{item}", rail.label())
}

/// Where the menu opens: at the pointer, or (a key) over the middle of the
/// screen, where a remote's focus can find it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MenuAt {
    Pointer(f64, f64),
    Key,
}

impl MenuAt {
    fn opened_by(self) -> &'static str {
        match self {
            Self::Pointer(..) => "pointer",
            Self::Key => "key",
        }
    }
}

/// The queues the menu may fill from here.
pub fn use_queues() -> Queues {
    let in_group = try_use_context::<Together>()
        .as_ref()
        .is_some_and(|t| t.view.read().active);
    Queues {
        video: try_use_context::<VideoQueueCtx>().is_some() && !in_group,
        music: try_use_context::<QueueCtx>().is_some(),
        playlists: try_use_context::<super::playlists::PlaylistPick>().is_some(),
    }
}

/// Whether a tile offers its menu here: not while the device's library is
/// shown (every action needs the server), nor where no app root provides
/// the marks (a page rendered on its own).
pub fn use_menu_offered() -> bool {
    let marks = try_use_context::<MarkPlayed>().is_some();
    marks && !offline_shown()
}

#[component]
pub fn TileMenu(item: Item, rail: TileRail, at: MenuAt, on_close: EventHandler<()>) -> Element {
    let queues = use_queues();
    let mark = try_use_context::<MarkPlayed>();
    let favourite = try_use_context::<MarkFavorite>();
    let remove = try_use_context::<RemoveResume>();
    let video_queue = try_use_context::<VideoQueueCtx>();
    let music_queue = try_use_context::<QueueCtx>();
    let flash = try_use_context::<Flash>();
    let ctx = try_use_context::<Ctx>();
    let pick = try_use_context::<super::playlists::PlaylistPick>();
    let entries = actions(&item, rail, queues);
    let first = first_id(item.id, rail);
    use_hook({
        let first = first.clone();
        move || super::focus_after_render(first)
    });
    let name = super::views::display_name(&item);
    let style = match at {
        // Kept on screen near the right and bottom edges.
        MenuAt::Pointer(x, y) => format!(
            "left: max(0.5rem, min({x}px, calc(100vw - 15rem))); top: max(0.5rem, min({y}px, calc(100vh - 20rem)));"
        ),
        MenuAt::Key => String::new(),
    };
    let class = match at {
        MenuAt::Pointer(..) => "pharos-tile-menu",
        MenuAt::Key => "pharos-tile-menu pharos-tile-menu--centred",
    };
    let kind = item.kind;
    let run = EventHandler::new(move |action: MenuAction| {
        platform::info(&action_line(action, &item, rail, at.opened_by()));
        let (id, name) = (item.id, super::views::display_name(&item));
        match action {
            MenuAction::RemoveResume => {
                if let Some(RemoveResume(remove)) = remove {
                    remove.call(ResumeRemoval {
                        id,
                        kind: item.kind,
                        name,
                        position_ms: item.position_ms,
                        rail: rail.label(),
                    });
                }
            }
            MenuAction::MarkPlayed | MenuAction::MarkUnplayed => {
                if let Some(MarkPlayed(mark)) = mark {
                    mark.call((id, action == MenuAction::MarkPlayed, name));
                }
            }
            MenuAction::Favourite | MenuAction::Unfavourite => {
                if let Some(MarkFavorite(mark)) = favourite {
                    mark.call((id, action == MenuAction::Favourite, name));
                }
            }
            MenuAction::AddToPlaylist => super::playlists::ask_to_add(
                pick,
                super::playlists::PickRequest {
                    items: vec![id],
                    name,
                    from: "tile_menu",
                },
            ),
            MenuAction::PlayNext | MenuAction::AddToQueue => {
                let next = action == MenuAction::PlayNext;
                let queue = if video_kind(item.kind) {
                    video_queue.map(|VideoQueueCtx(q, _)| q)
                } else {
                    music_queue.map(|QueueCtx(q)| q)
                };
                if let Some(queue) = queue {
                    queue_item(queue, item.clone(), next, ctx, flash);
                }
            }
        }
        on_close.call(());
    });
    rsx! {
        div { class: "pharos-tile-menu-root",
        div {
            class: "pharos-tile-menu-scrim",
            onclick: move |evt: MouseEvent| {
                evt.stop_propagation();
                on_close.call(());
            },
            oncontextmenu: move |evt: MouseEvent| {
                evt.prevent_default();
                on_close.call(());
            },
        }
        div {
            class,
            style,
            role: "dialog",
            aria_modal: "true",
            aria_label: "Options for {name}",
            "data-tile-menu": "{rail.label()}",
            // aria-modal keeps the arrow keys, Home and End and the TV's
            // moves inside the menu. Tab closes it, as a menu does, handing
            // focus back to the tile, so the focus never sits on the page
            // behind an open menu that Escape could then not reach (CR).
            // No inert hold here: an action can open another dialog (Add
            // to playlist) as this one closes, and two holds would fight.
            onkeydown: move |evt: KeyboardEvent| {
                if matches!(evt.key(), Key::Named(NamedKey::Escape | NamedKey::Tab)) {
                    evt.prevent_default();
                    evt.stop_propagation();
                    on_close.call(());
                }
            },
            for (i, action) in entries.into_iter().enumerate() {
                button {
                    key: "{action.label()}",
                    id: (i == 0).then(|| first.clone()),
                    class: "pharos-tile-menu-item",
                    r#type: "button",
                    "data-menu-action": action.label(),
                    onclick: move |evt: MouseEvent| {
                        evt.prevent_default();
                        evt.stop_propagation();
                        run.call(action);
                    },
                    {action.text(kind, rail)}
                }
            }
        }
        }
    }
}

/// Puts `item` on its queue, the front for Play next, the end for Add to
/// queue, and says so on the flash line. An album's songs are fetched
/// first; that outlives the menu, which has closed by then.
fn queue_item(
    mut queue: Signal<super::queue::Queue>,
    item: Item,
    next: bool,
    ctx: Option<Ctx>,
    flash: Option<Flash>,
) {
    let name = super::views::display_name(&item);
    let say = move |line: String, error: bool| {
        if let Some(flash) = flash {
            flash.say(line, error);
        }
    };
    let place = move |tracks: Vec<Track>, queue: &mut super::queue::Queue| {
        if next {
            queue.play_next(tracks);
        } else {
            queue.add(tracks);
        }
    };
    let done = move |name: &str| {
        if next {
            format!("{name} plays next.")
        } else {
            format!("{name} added to the queue.")
        }
    };
    match item.kind {
        ItemKind::Album => {
            let Some(api) = ctx.and_then(|c| c.peek_library()) else {
                say(format!("Could not queue {name}."), true);
                return;
            };
            // The queue is the signed-in user's; one that changed hands
            // while the songs were fetched (a sign-out, another sign-in)
            // must not get this user's album (CR).
            // Until the account is known the queue has no owner, and the
            // songs could not be told from another user's: say so now.
            let Some(owner) = queue.peek().owner().map(str::to_owned) else {
                platform::info(&format!(
                    "pharos: tile menu queue verdict=refused reason=no_queue_owner item={}",
                    item.id
                ));
                say(format!("Could not queue {name}: still signing in."), true);
                return;
            };
            spawn_forever(async move {
                let action = if next { "play_next" } else { "add_to_queue" };
                let listed =
                    list_all(&api, &call("tile_menu", action), item.id, None, INDEX_ORDER).await;
                let now = queue.peek().owner().map(str::to_owned);
                if now.as_deref() != Some(owner.as_str()) {
                    platform::info(&format!(
                        "pharos: tile menu queue verdict=dropped reason=queue_changed_hands item={} has_owner={}",
                        item.id,
                        now.is_some()
                    ));
                    return;
                }
                match listed {
                    Ok(items) => {
                        let songs: Vec<Track> = items
                            .iter()
                            .filter(|i| i.kind == ItemKind::Audio)
                            .map(Track::from)
                            .collect();
                        if songs.is_empty() {
                            say(format!("{name} has no songs to queue."), true);
                            return;
                        }
                        place(songs, &mut queue.write());
                        say(done(&name), false);
                    }
                    Err(e) => {
                        platform::warn(&format!(
                            "pharos: tile menu queue failed item={} error={e}",
                            item.id
                        ));
                        say(format!("Could not queue {name}."), true);
                    }
                }
            });
        }
        kind if video_kind(kind) => {
            place(vec![Track::video(&item)], &mut queue.write());
            say(done(&name), false);
        }
        _ => {
            place(vec![Track::from(&item)], &mut queue.write());
            say(done(&name), false);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    fn item(kind: ItemKind) -> Item {
        Item {
            id: ItemRef::Real(5),
            kind,
            name: "Film A".into(),
            year: None,
            runtime_ms: 0,
            image: None,
            played: false,
            favorite: false,
            position_ms: 0,
            series_name: None,
            season: None,
            episode: None,
            parent: None,
            library_kind: None,
            imdb_rating: None,
            critic_rating: None,
            artist: None,
            stereo: None,
            damaged: false,
            new_children: 0,
            audiobook: false,
        }
    }

    const BOTH: Queues = Queues {
        video: true,
        music: true,
        playlists: true,
    };

    /// FR-402: a part-watched film on Continue watching offers every action,
    /// Remove first.
    #[test]
    fn a_resume_tile_offers_remove_then_the_rest() {
        let mut film = item(ItemKind::Movie);
        film.position_ms = 1000;
        assert_eq!(
            actions(&film, TileRail::ContinueWatching, BOTH),
            vec![
                MenuAction::RemoveResume,
                MenuAction::MarkPlayed,
                MenuAction::PlayNext,
                MenuAction::AddToQueue,
                MenuAction::AddToPlaylist,
                MenuAction::Favourite,
            ]
        );
        // Off the resume rails there is nothing to remove.
        assert!(!actions(&film, TileRail::Latest, BOTH).contains(&MenuAction::RemoveResume));
    }

    #[test]
    fn marks_follow_the_tiles_state_and_kind() {
        let mut song = item(ItemKind::Audio);
        song.played = true;
        song.favorite = true;
        song.position_ms = 10;
        let got = actions(&song, TileRail::ContinueListening, BOTH);
        assert_eq!(got[0], MenuAction::RemoveResume);
        assert!(got.contains(&MenuAction::MarkUnplayed));
        assert!(got.contains(&MenuAction::Unfavourite));
        assert_eq!(
            MenuAction::RemoveResume.text(ItemKind::Audio, TileRail::ContinueListening),
            "Remove from Continue listening"
        );
        assert_eq!(
            MenuAction::MarkUnplayed.text(ItemKind::Audio, TileRail::Other),
            "Mark unplayed"
        );
        assert_eq!(
            MenuAction::MarkPlayed.text(ItemKind::Episode, TileRail::Other),
            "Mark watched"
        );
    }

    /// V853: in a group the video queue is not offered, so neither are its
    /// entries; a series has no queue entries at all.
    /// CR: a box set's synthetic id names no folder the server can mark, so
    /// it gets no Favourite entry; a kind with no actions at all (one this
    /// app cannot read) gets no menu, which `PosterTile` checks.
    /// Disarm check: with `Collection` dropped from the list, a box set
    /// offers Favourite again.
    #[test]
    fn box_sets_offer_no_favourite_and_unknown_kinds_nothing() {
        let all = Queues {
            video: true,
            music: true,
            playlists: true,
        };
        assert!(!actions(&item(ItemKind::Collection), TileRail::Other, all)
            .iter()
            .any(|a| matches!(a, MenuAction::Favourite | MenuAction::Unfavourite)));
        assert!(actions(&item(ItemKind::Other), TileRail::Other, all).is_empty());
    }

    #[test]
    fn queue_entries_need_their_queue() {
        let film = item(ItemKind::Movie);
        let music_only = Queues {
            video: false,
            music: true,
            playlists: false,
        };
        assert!(!actions(&film, TileRail::Other, music_only).contains(&MenuAction::PlayNext));
        assert!(actions(&item(ItemKind::Album), TileRail::Other, music_only)
            .contains(&MenuAction::PlayNext));
        assert!(!actions(&item(ItemKind::Series), TileRail::Other, BOTH)
            .contains(&MenuAction::PlayNext));
        assert!(actions(&item(ItemKind::Library), TileRail::Other, BOTH).is_empty());
    }

    /// The signal: each action's line names the action, the kind and the
    /// rail, from stable strings.
    #[test]
    fn each_action_logs_its_kind_and_rail() {
        let film = item(ItemKind::Movie);
        assert_eq!(
            action_line(MenuAction::RemoveResume, &film, TileRail::ContinueWatching, "key"),
            "pharos: ui_action=tile_menu.remove_resume item=5 kind=Movie rail=continue_watching opened_by=key"
        );
        let all = [
            MenuAction::RemoveResume,
            MenuAction::MarkPlayed,
            MenuAction::MarkUnplayed,
            MenuAction::PlayNext,
            MenuAction::AddToQueue,
            MenuAction::AddToPlaylist,
            MenuAction::Favourite,
            MenuAction::Unfavourite,
        ];
        let labels: std::collections::BTreeSet<_> = all.iter().map(|a| a.label()).collect();
        assert_eq!(labels.len(), all.len());
        let rails = [
            TileRail::ContinueWatching,
            TileRail::ContinueListening,
            TileRail::NextUp,
            TileRail::Latest,
            TileRail::Other,
        ];
        let labels: std::collections::BTreeSet<_> = rails.iter().map(|r| r.label()).collect();
        assert_eq!(labels.len(), rails.len());
    }
}
