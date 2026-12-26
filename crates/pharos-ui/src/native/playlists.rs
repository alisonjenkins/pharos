//! Hand-made playlists (spec 051 FR-404): Add to playlist on a song, an
//! album, a film or episode and the tile menu; Save as playlist in the
//! queue panel; a playlist's own page, where its entries are played,
//! reordered and removed; and the Playlists tab, where each is marked a list
//! beside the mixes. The listen view does not change.
//!
//! Every action logs one `pharos: ui_action=playlist.<action>` line; the
//! server counts them in `pharos_playlist_total{action,outcome}`.

use dioxus::core::spawn_forever;
use dioxus::prelude::*;
use pharos_client::api::{Item, ItemKind, ItemRef, NativeApi, PlaylistEntry, PlaylistInfo};

use super::app::{call, Ctx, Flash};
use super::platform;
use super::queue::{video_kind, QueueCtx, Track, VideoQueueCtx};
use super::route::Route;
use super::views::{display_name, Link, Nav};

/// What Add to playlist was asked for: the items, the name the dialog and
/// the flash line use, and where it was pressed.
#[derive(Debug, Clone, PartialEq)]
pub struct PickRequest {
    pub items: Vec<ItemRef>,
    pub name: String,
    /// A stable label: `tile_menu`, `song`, `album`, `title`.
    pub from: &'static str,
}

/// The open Add to playlist dialog, provided by the app root, which draws
/// the dialog, so an add outlives the menu or row that asked for it.
#[derive(Clone, Copy)]
pub struct PlaylistPick(pub Signal<Option<PickRequest>>);

/// Counts playlist changes this app made, so a shelf on screen beside the
/// queue panel (or anywhere) lists a playlist saved there without a remount.
#[derive(Clone, Copy)]
pub struct PlaylistRev(pub Signal<u32>);

/// Notes one more playlist change.
fn bump(rev: Option<PlaylistRev>) {
    if let Some(PlaylistRev(mut n)) = rev {
        let next = n.peek().wrapping_add(1);
        n.set(next);
    }
}

/// Opens the Add to playlist dialog, where the app root provides it.
pub fn ask_to_add(pick: Option<PlaylistPick>, request: PickRequest) {
    if let Some(PlaylistPick(mut open)) = pick {
        platform::info(&format!(
            "pharos: ui_action=playlist.pick from={} items={}",
            request.from,
            request.items.len()
        ));
        open.set(Some(request));
    }
}

/// Whether `kind` can go in a playlist.
pub fn listable(kind: ItemKind) -> bool {
    matches!(
        kind,
        ItemKind::Audio | ItemKind::Album | ItemKind::Movie | ItemKind::Episode
    )
}

/// The flash line once items are added.
pub fn added_line(name: &str, playlist: &str) -> String {
    format!("Added {name} to {playlist}.")
}

/// How many entries, in words.
pub fn count_text(count: u32) -> String {
    match count {
        1 => "1 item".to_owned(),
        n => format!("{n} items"),
    }
}

const PICKER_FIRST_ID: &str = "pharos-playlist-pick-first";
const PICKER_NAME_ID: &str = "pharos-playlist-pick-name";

/// The Add to playlist dialog, drawn by the app root while asked for.
#[component]
pub fn PlaylistPicker(request: PickRequest) -> Element {
    let pick = try_use_context::<PlaylistPick>();
    let ctx = try_use_context::<Ctx>();
    let flash = try_use_context::<Flash>();
    let rev = try_use_context::<PlaylistRev>();
    let mut new_name = use_signal(String::new);
    // The page behind is inert while the picker is up: Tab cannot leave it,
    // and Escape keeps reaching it (CR #1618).
    super::views::use_modal_hold(".pharos-playlist-pick-root");
    let lists = use_resource(move || {
        let api = ctx.and_then(|c| c.api.peek().clone());
        async move {
            let api = api?;
            Some(
                api.playlists(&call("playlist_pick", "list"))
                    .await
                    .map_err(|e| e.to_string()),
            )
        }
    });
    use_hook(|| super::focus_after_render(PICKER_NAME_ID.to_owned()));
    let close = move || {
        if let Some(PlaylistPick(mut p)) = pick {
            p.set(None);
        }
    };
    let say = move |line: String, error: bool| {
        if let Some(flash) = flash {
            flash.say(line, error);
        }
    };
    // The add runs outside this dialog, which has closed by its answer.
    let add_to = {
        let request = request.clone();
        move |playlist: PlaylistInfo| {
            let Some(api) = ctx.and_then(|c| c.api.peek().clone()) else {
                return;
            };
            let request = request.clone();
            spawn_forever(async move {
                let result = api
                    .add_to_playlist(&call("playlist_pick", "add"), &playlist.id, &request.items)
                    .await;
                platform::info(&format!(
                    "pharos: ui_action=playlist.add from={} items={} ok={}",
                    request.from,
                    request.items.len(),
                    result.is_ok()
                ));
                match result {
                    Ok(now) => {
                        bump(rev);
                        say(added_line(&request.name, &now.name), false);
                    }
                    Err(e) => say(
                        format!("Couldn't add {} to {}: {e}", request.name, playlist.name),
                        true,
                    ),
                }
            });
            close();
        }
    };
    let create = {
        let request = request.clone();
        move || {
            let name = new_name.peek().trim().to_owned();
            if name.is_empty() {
                return;
            }
            let Some(api) = ctx.and_then(|c| c.api.peek().clone()) else {
                return;
            };
            let request = request.clone();
            spawn_forever(async move {
                let result = api
                    .create_playlist(&call("playlist_pick", "create"), &name, &request.items)
                    .await;
                platform::info(&format!(
                    "pharos: ui_action=playlist.create from={} items={} ok={}",
                    request.from,
                    request.items.len(),
                    result.is_ok()
                ));
                match result {
                    Ok(made) => {
                        bump(rev);
                        say(added_line(&request.name, &made.name), false);
                    }
                    Err(e) => say(format!("Couldn't make the playlist {name}: {e}"), true),
                }
            });
            close();
        }
    };
    let create_on_enter = create.clone();
    let listed = lists.read().clone().flatten();
    rsx! {
        div { class: "pharos-playlist-pick-root",
        div { class: "pharos-tile-menu-scrim", onclick: move |_| close() }
        div {
            class: "pharos-tile-menu pharos-tile-menu--centred pharos-playlist-pick",
            role: "dialog",
            aria_modal: "true",
            aria_label: "Add {request.name} to a playlist",
            onkeydown: move |evt: KeyboardEvent| {
                if evt.key() == Key::Named(NamedKey::Escape) {
                    evt.prevent_default();
                    evt.stop_propagation();
                    close();
                }
            },
            p { class: "pharos-playlist-pick-title", "Add {request.name} to" }
            match listed {
                None => rsx! { p { class: "pharos-muted pharos-playlist-pick-note", "Loading your playlists…" } },
                Some(Err(e)) => rsx! { p { class: "pharos-playlist-pick-note", role: "alert", "Couldn't load your playlists: {e}" } },
                Some(Ok(all)) => rsx! {
                    for (i, p) in all.into_iter().enumerate() {
                        {
                            let add_to = add_to.clone();
                            let label = format!("{} · {}", p.name, count_text(p.count));
                            rsx! {
                                button {
                                    key: "{p.id}",
                                    id: (i == 0).then_some(PICKER_FIRST_ID),
                                    class: "pharos-tile-menu-item",
                                    r#type: "button",
                                    "data-playlist": "{p.id}",
                                    onclick: move |_| add_to(p.clone()),
                                    "{label}"
                                }
                            }
                        }
                    }
                },
            }
            form {
                class: "pharos-playlist-pick-new",
                onsubmit: move |evt: FormEvent| {
                    evt.prevent_default();
                    create_on_enter();
                },
                label { r#for: PICKER_NAME_ID, class: "pharos-muted", "New playlist" }
                input {
                    id: PICKER_NAME_ID,
                    class: "pharos-input",
                    r#type: "text",
                    maxlength: "128",
                    value: "{new_name}",
                    oninput: move |evt: FormEvent| new_name.set(evt.value()),
                    // Typed letters stay in the field; Escape goes on to
                    // the dialog, which closes.
                    onkeydown: move |evt: KeyboardEvent| {
                        if evt.key() != Key::Named(NamedKey::Escape) {
                            evt.stop_propagation();
                        }
                    },
                }
                button {
                    class: "pharos-button pharos-button-secondary",
                    r#type: "submit",
                    disabled: new_name().trim().is_empty(),
                    "Make playlist"
                }
            }
        }
        }
    }
}

/// The user's playlists in the music Playlists tab, each marked a list.
#[component]
pub fn PlaylistShelf() -> Element {
    let ctx = try_use_context::<Ctx>();
    let rev = try_use_context::<PlaylistRev>();
    let lists = use_resource(move || {
        // Read to subscribe: a playlist saved or changed elsewhere reloads it.
        let _changes = rev.map(|PlaylistRev(n)| n());
        let api = ctx.and_then(|c| c.api.read().clone());
        async move {
            let api = api?;
            Some(
                api.playlists(&call("playlists", "list"))
                    .await
                    .map_err(|e| e.to_string()),
            )
        }
    });
    let listed = lists.read().clone().flatten();
    rsx! { PlaylistTiles { listed } }
}

/// The playlist tiles as loaded: `None` while loading.
#[component]
pub fn PlaylistTiles(listed: Option<Result<Vec<PlaylistInfo>, String>>) -> Element {
    rsx! {
        section { class: "pharos-mix-shelf pharos-playlist-shelf", aria_label: "Your playlists",
            match listed {
                None => rsx! {},
                Some(Err(e)) => rsx! { p { class: "pharos-mix-shelf-note", role: "alert", "Couldn't load your playlists: {e}" } },
                Some(Ok(all)) if all.is_empty() => rsx! {
                    p { class: "pharos-muted pharos-mix-shelf-note",
                        "Playlists you make with Add to playlist, or Save as playlist in the queue, show here."
                    }
                },
                Some(Ok(all)) => rsx! {
                    ul { class: "pharos-mix-tiles",
                        for p in all {
                            li { key: "{p.id}", class: "pharos-mix-tile", "data-kind": "list",
                                Link { to: Route::Playlist(p.id.clone()), class: "pharos-mix-tile-play",
                                    span { class: "pharos-mix-tile-art", aria_hidden: "true",
                                        super::listen::Icon { path: ICON_PLAYLIST }
                                    }
                                    span { class: "pharos-mix-tile-name", "{p.name}" }
                                    span { class: "pharos-muted pharos-mix-tile-rules",
                                        span { class: "pharos-mix-tile-kind", "List" }
                                        " · {count_text(p.count)}"
                                    }
                                }
                            }
                        }
                    }
                },
            }
        }
    }
}

/// "Library add": a stack with a plus, for Add to playlist and list tiles.
pub const ICON_PLAYLIST: &str = "M4 6H2v14c0 1.1.9 2 2 2h14v-2H4V6Zm16-4H8c-1.1 0-2 .9-2 2v12c0 1.1.9 2 2 2h12c1.1 0 2-.9 2-2V4c0-1.1-.9-2-2-2Zm-1 9h-4v4h-2v-4H9V9h4V5h2v4h4v2Z";

/// A playlist and its entries, as its page loads them.
#[derive(Debug, Clone, PartialEq)]
pub struct Loaded {
    pub info: PlaylistInfo,
    pub entries: Vec<PlaylistEntry>,
}

async fn load(api: &NativeApi, id: &str) -> Result<Loaded, String> {
    let all = api
        .playlists(&call("playlist", "load"))
        .await
        .map_err(|e| e.to_string())?;
    let Some(info) = all.into_iter().find(|p| p.id == id) else {
        return Err("this playlist is gone, or is not yours".to_owned());
    };
    let entries = api
        .playlist_entries(&call("playlist", "load"), id)
        .await
        .map_err(|e| e.to_string())?;
    Ok(Loaded { info, entries })
}

/// What a playlist row asks for.
#[derive(Debug, Clone, PartialEq)]
pub enum RowAction {
    Move { entry: String, to: u32 },
    Remove { entry: String, name: String },
}

impl RowAction {
    fn label(&self) -> &'static str {
        match self {
            Self::Move { .. } => "move",
            Self::Remove { .. } => "remove",
        }
    }
}

/// A playlist's own page: Play, Delete, and each entry with Up, Down and
/// Remove.
#[component]
pub fn PlaylistScreen(id: String) -> Element {
    let ctx = try_use_context::<Ctx>();
    let flash = try_use_context::<Flash>();
    let nav = try_use_context::<Nav>();
    let music = try_use_context::<QueueCtx>();
    let videos = try_use_context::<VideoQueueCtx>();
    let stage = try_use_context::<super::stage::StageCtx>();
    let changes = try_use_context::<PlaylistRev>();
    let mut rev = use_signal(|| 0u32);
    let shown = id.clone();
    let loaded = use_resource(use_reactive!(|(shown,)| {
        let api = ctx.and_then(|c| c.api.read().clone());
        let _ = rev();
        async move {
            let api = api?;
            Some(load(&api, &shown).await)
        }
    }));
    let say = move |line: String, error: bool| {
        if let Some(flash) = flash {
            flash.say(line, error);
        }
    };
    let pid = id.clone();
    let on_row = move |action: RowAction| {
        let Some(api) = ctx.and_then(|c| c.api.peek().clone()) else {
            return;
        };
        let pid = pid.clone();
        spawn(async move {
            let what = action.label();
            let result = match &action {
                RowAction::Move { entry, to } => api
                    .move_playlist_entry(&call("playlist", "move"), &pid, entry, *to)
                    .await
                    .map(|_| ()),
                RowAction::Remove { entry, .. } => api
                    .remove_from_playlist(&call("playlist", "remove"), &pid, entry)
                    .await
                    .map(|_| ()),
            };
            platform::info(&format!(
                "pharos: ui_action=playlist.{what} ok={}",
                result.is_ok()
            ));
            if let Err(e) = result {
                let line = match &action {
                    RowAction::Remove { name, .. } => format!("Couldn't remove {name}: {e}"),
                    RowAction::Move { .. } => format!("Couldn't move that: {e}"),
                };
                say(line, true);
            } else {
                bump(changes);
            }
            rev += 1;
        });
    };
    let pid = id.clone();
    let mut confirming = use_signal(|| false);
    let on_delete = move |name: String| {
        let Some(api) = ctx.and_then(|c| c.api.peek().clone()) else {
            return;
        };
        let pid = pid.clone();
        spawn_forever(async move {
            let result = api.delete_playlist(&call("playlist", "delete"), &pid).await;
            platform::info(&format!(
                "pharos: ui_action=playlist.delete ok={}",
                result.is_ok()
            ));
            match result {
                Ok(()) => {
                    bump(changes);
                    say(format!("Deleted {name}."), false);
                    if let Some(nav) = nav {
                        nav.0.call(Route::Home);
                    }
                }
                Err(e) => say(format!("Couldn't delete {name}: {e}"), true),
            }
        });
    };
    let on_play = move |entries: Vec<PlaylistEntry>| {
        let items: Vec<Item> = entries.into_iter().map(|e| e.item).collect();
        let Some(first) = items.first().cloned() else {
            return;
        };
        let (video, tracks) = play_tracks(&items, first.kind);
        platform::info(&format!(
            "pharos: ui_action=playlist.play video={video} queued={}",
            tracks.len()
        ));
        let queue = if video {
            videos.map(|VideoQueueCtx(q, _)| q)
        } else {
            music.map(|QueueCtx(q)| q)
        };
        if let Some(mut queue) = queue {
            let playing = stage.and_then(|super::stage::StageCtx(s)| s.peek().started_item(video));
            queue_list(&mut queue.write(), tracks, playing, video);
        }
        if let Some(nav) = nav {
            nav.0.call(Route::Watch(first.id));
        }
    };
    let state = loaded.read().clone().flatten();
    match state {
        None => rsx! { super::views::Loading {} },
        Some(Err(e)) => rsx! {
            div { class: "pharos-empty", role: "alert", p { "Couldn't open this playlist: {e}" } }
        },
        Some(Ok(l)) => rsx! {
            PlaylistView {
                loaded: l,
                confirming: confirming(),
                on_row,
                on_play,
                on_delete: move |name: String| {
                    if *confirming.peek() {
                        confirming.set(false);
                        on_delete(name);
                    } else {
                        confirming.set(true);
                    }
                },
                on_cancel_delete: move |_| confirming.set(false),
            }
        },
    }
}

/// A loaded playlist page, with no IO of its own.
#[component]
pub fn PlaylistView(
    loaded: Loaded,
    #[props(default)] confirming: bool,
    on_row: EventHandler<RowAction>,
    on_play: EventHandler<Vec<PlaylistEntry>>,
    on_delete: EventHandler<String>,
    on_cancel_delete: EventHandler<()>,
) -> Element {
    let Loaded { info, entries } = loaded;
    let total = entries.len();
    let name = info.name.clone();
    let all = entries.clone();
    rsx! {
        div { class: "pharos-playlist",
            h1 { class: "pharos-playlist-title", "{info.name}" }
            p { class: "pharos-muted", span { class: "pharos-mix-tile-kind", "List" } " · {count_text(info.count)}" }
            div { class: "pharos-playlist-actions",
                if total > 0 {
                    button {
                        id: super::views::MAIN_ACTION,
                        class: "pharos-button",
                        r#type: "button",
                        "data-key-action": "play",
                        onclick: move |_| on_play.call(all.clone()),
                        "Play"
                    }
                }
                if confirming {
                    span { role: "alert", "Delete {name}? " }
                    button {
                        class: "pharos-button pharos-button-secondary",
                        r#type: "button",
                        onclick: move |_| on_cancel_delete.call(()),
                        "Cancel"
                    }
                    button {
                        class: "pharos-button pharos-button-secondary pharos-account-danger",
                        r#type: "button",
                        onclick: {
                            let name = name.clone();
                            move |_| on_delete.call(name.clone())
                        },
                        "Delete playlist"
                    }
                } else {
                    button {
                        class: "pharos-button pharos-button-secondary",
                        r#type: "button",
                        onclick: {
                            let name = name.clone();
                            move |_| on_delete.call(name.clone())
                        },
                        "Delete"
                    }
                }
            }
            if entries.is_empty() {
                p { class: "pharos-muted", "Nothing here yet. Use Add to playlist on a song, album, film or episode." }
            }
            ol { class: "pharos-playlist-entries", "data-keys": "list",
                for (at, e) in entries.into_iter().enumerate() {
                    PlaylistRow { key: "{e.entry_id}", entry: e, at, total, on_row }
                }
            }
        }
    }
}

#[component]
fn PlaylistRow(
    entry: PlaylistEntry,
    at: usize,
    total: usize,
    on_row: EventHandler<RowAction>,
) -> Element {
    let name = display_name(&entry.item);
    let to = match entry.item.kind {
        ItemKind::Audio => Route::Watch(entry.item.id),
        _ => Route::Title(entry.item.id),
    };
    let index = u32::try_from(at).unwrap_or(u32::MAX);
    let (up, down, gone) = (
        entry.entry_id.clone(),
        entry.entry_id.clone(),
        entry.entry_id,
    );
    let gone_name = name.clone();
    rsx! {
        li { class: "pharos-playlist-entry",
            span { class: "pharos-track-number pharos-muted", "{at + 1}" }
            Link { to, class: "pharos-playlist-entry-name", "{name}" }
            button {
                class: "pharos-queue-button",
                r#type: "button",
                aria_label: "Move {name} up",
                title: "Move up",
                disabled: at == 0,
                onclick: move |_| on_row.call(RowAction::Move { entry: up.clone(), to: index.saturating_sub(1) }),
                "↑"
            }
            button {
                class: "pharos-queue-button",
                r#type: "button",
                aria_label: "Move {name} down",
                title: "Move down",
                disabled: at + 1 >= total,
                onclick: move |_| on_row.call(RowAction::Move { entry: down.clone(), to: index + 1 }),
                "↓"
            }
            button {
                class: "pharos-queue-button",
                r#type: "button",
                aria_label: "Remove {name} from the playlist",
                title: "Remove",
                onclick: move |_| on_row.call(RowAction::Remove { entry: gone.clone(), name: gone_name.clone() }),
                "✕"
            }
        }
    }
}

const SAVE_NAME_ID: &str = "pharos-queue-save-name";

/// What a queue saved as a playlist holds: the song playing first, then the
/// queue in order. Until the queue has been told the playing song started
/// (`started` false), that song is still the queue's first entry too and is
/// saved once; after, a copy of it in the queue is a repeat the listener
/// queued, and is kept.
pub fn queue_items(items: &[ItemRef], started: bool) -> Vec<ItemRef> {
    let mut out: Vec<ItemRef> = Vec::with_capacity(items.len());
    for (i, id) in items.iter().enumerate() {
        if i == 1 && !started && out.first() == Some(id) {
            continue;
        }
        out.push(*id);
    }
    out
}

/// What Play on a playlist queues (051 FR-404): every entry of the first
/// one's sort (songs, or films and episodes), the first one too. The
/// player takes a song that starts at the queue's head out of the queue;
/// one started from outside it would bring the rest of its album along
/// after the list.
pub fn play_tracks(items: &[Item], first: ItemKind) -> (bool, Vec<Track>) {
    let video = video_kind(first);
    let tracks = items
        .iter()
        .filter(|i| video_kind(i.kind) == video)
        .map(|i| {
            if video {
                Track::video(i)
            } else {
                Track::from(i)
            }
        })
        .collect();
    (video, tracks)
}

/// Queues Play's `tracks` next. When the first is the item on the stage
/// whose start the queue has heard (`playing`, `Stage::started_item`), that
/// player goes on and never starts it again, so it would stay at the
/// queue's head and play twice: it is left out (CR #1618). A closed player
/// gives none, and so does a play still loading (its neighbours pending),
/// whose start takes the first entry itself when it lands. The video queue
/// (`video`) never records a started item (`Queue::current`): its take on
/// mounting is what `playing` stands for there.
pub fn queue_list(
    queue: &mut super::queue::Queue,
    mut tracks: Vec<Track>,
    playing: Option<ItemRef>,
    video: bool,
) {
    if tracks
        .first()
        .is_some_and(|t| playing == Some(t.id) && (video || queue.current() == Some(t.id)))
    {
        tracks.remove(0);
    }
    queue.play_next(tracks);
}

/// Save as playlist, in the queue panel (051 FR-404): a name, then the
/// queue becomes a new playlist.
#[component]
pub fn SaveQueue(items: Vec<ItemRef>) -> Element {
    let ctx = try_use_context::<Ctx>();
    let flash = try_use_context::<Flash>();
    let music = try_use_context::<QueueCtx>();
    let rev = try_use_context::<PlaylistRev>();
    let mut open = use_signal(|| false);
    let mut name = use_signal(String::new);
    if ctx.is_none() || super::views::offline_shown() {
        return rsx! {};
    }
    let mut save = move |items: Vec<ItemRef>| {
        let title = name.peek().trim().to_owned();
        let Some(api) = ctx.and_then(|c| c.api.peek().clone()) else {
            return;
        };
        if title.is_empty() {
            return;
        }
        // The playing song (first in `items`) has left the queue once the
        // queue knows it started.
        let started = music.is_some_and(|QueueCtx(q)| {
            items
                .first()
                .is_some_and(|p| q.peek().current() == Some(*p))
        });
        let items = queue_items(&items, started);
        spawn_forever(async move {
            let result = api
                .create_playlist(&call("queue", "save_playlist"), &title, &items)
                .await;
            platform::info(&format!(
                "pharos: ui_action=playlist.save_queue items={} ok={}",
                items.len(),
                result.is_ok()
            ));
            if result.is_ok() {
                bump(rev);
            }
            if let Some(flash) = flash {
                match result {
                    Ok(made) => flash.say(format!("Saved the queue as {}.", made.name), false),
                    Err(e) => flash.say(format!("Couldn't save the queue: {e}"), true),
                }
            }
        });
        open.set(false);
        name.set(String::new());
    };
    if !open() {
        return rsx! {
            button {
                class: "pharos-chip pharos-queue-save",
                r#type: "button",
                "data-key-action": "save-playlist",
                onclick: move |_| {
                    open.set(true);
                    super::focus_after_render(SAVE_NAME_ID.to_owned());
                },
                "Save as playlist"
            }
        };
    }
    rsx! {
        form {
            class: "pharos-queue-save-form",
            onsubmit: move |evt: FormEvent| {
                evt.prevent_default();
                save(items.clone());
            },
            label { r#for: SAVE_NAME_ID, class: "pharos-muted", "Playlist name" }
            input {
                id: SAVE_NAME_ID,
                class: "pharos-input",
                r#type: "text",
                maxlength: "128",
                value: "{name}",
                oninput: move |evt: FormEvent| name.set(evt.value()),
                // Every key stays in the field: the player around the
                // queue panel reads `m` as mute and digits as seeks.
                onkeydown: move |evt: KeyboardEvent| {
                    evt.stop_propagation();
                    if evt.key() == Key::Named(NamedKey::Escape) {
                        open.set(false);
                    }
                },
            }
            button { class: "pharos-chip", r#type: "submit", disabled: name().trim().is_empty(), "Save" }
            button { class: "pharos-chip", r#type: "button", onclick: move |_| open.set(false), "Cancel" }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    fn item(id: u64, name: &str, kind: ItemKind) -> Item {
        Item {
            id: ItemRef::Real(id),
            kind,
            name: name.into(),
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

    fn render(body: impl Fn() -> Element + 'static) -> String {
        let body: std::rc::Rc<dyn Fn() -> Element> = std::rc::Rc::new(body);
        let mut dom = VirtualDom::new_with_props(
            |body: std::rc::Rc<dyn Fn() -> Element>| {
                use_context_provider(|| Nav(EventHandler::new(|_: Route| {})));
                body()
            },
            body,
        );
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    /// The song playing is often still the queue's first: it is saved once.
    #[test]
    fn a_saved_queue_starts_with_the_song_playing_once() {
        let (a, b) = (ItemRef::Real(1), ItemRef::Real(2));
        assert_eq!(queue_items(&[a, a, b], false), [a, b]);
        assert_eq!(queue_items(&[a, b, a], false), [a, b, a]);
        assert_eq!(queue_items(&[b], false), [b]);
        // Once the playing song has left the queue, a copy still queued is
        // a repeat the listener asked for (CR #1618).
        assert_eq!(queue_items(&[a, a, b], true), [a, a, b]);
    }

    /// FR-404: a playlist's page lists its entries in order, each with Up,
    /// Down and Remove, the first unable to go up and the last down, and is
    /// marked a list.
    #[test]
    fn a_playlist_page_lists_entries_with_their_controls() {
        let loaded = Loaded {
            info: PlaylistInfo {
                id: "ab".into(),
                name: "Road trip".into(),
                count: 2,
                art: None,
            },
            entries: vec![
                PlaylistEntry {
                    entry_id: "e1".into(),
                    item: item(1, "Song A", ItemKind::Audio),
                },
                PlaylistEntry {
                    entry_id: "e2".into(),
                    item: item(2, "Film A", ItemKind::Movie),
                },
            ],
        };
        let html = render(move || {
            rsx! {
                PlaylistView {
                    loaded: loaded.clone(),
                    on_row: |_| {},
                    on_play: |_| {},
                    on_delete: |_| {},
                    on_cancel_delete: |_| {},
                }
            }
        });
        assert!(
            html.contains(">Road trip<") && html.contains(">List<"),
            "{html}"
        );
        assert!(html.contains("· 2 items"), "{html}");
        let a = html.find(">Song A<").expect("Song A");
        let b = html.find(">Film A<").expect("Film A");
        assert!(a < b, "{html}");
        // Song A plays from its row; a film opens its page.
        assert!(html.contains(r#"href="/ui/watch/1""#) && html.contains(r#"href="/ui/title/2""#));
        let up_a = html.find(r#"aria-label="Move Song A up""#).unwrap();
        assert!(
            html[up_a..].split('>').next().unwrap().contains("disabled"),
            "{html}"
        );
        let down_b = html.find(r#"aria-label="Move Film A down""#).unwrap();
        assert!(
            html[down_b..]
                .split('>')
                .next()
                .unwrap()
                .contains("disabled"),
            "{html}"
        );
        let down_a = html.find(r#"aria-label="Move Song A down""#).unwrap();
        assert!(
            !html[down_a..]
                .split('>')
                .next()
                .unwrap()
                .contains("disabled"),
            "{html}"
        );
        assert!(
            html.contains(r#"aria-label="Remove Song A from the playlist""#),
            "{html}"
        );
        assert!(
            html.contains(">Play<") && html.contains(">Delete<"),
            "{html}"
        );
    }

    /// The Playlists tab marks each hand-made playlist a list and links its
    /// page; with none it says how to make one.
    #[test]
    fn the_shelf_marks_lists_and_links_them() {
        let listed = Some(Ok(vec![PlaylistInfo {
            id: "0f1e".into(),
            name: "Road trip".into(),
            count: 1,
            art: None,
        }]));
        let html = render(move || rsx! { PlaylistTiles { listed: listed.clone() } });
        assert!(
            html.contains(r#"data-kind="list""#)
                && html.contains(r#"href="/ui/playlist/0f1e""#)
                && html.contains(">List<")
                && html.contains("1 item"),
            "{html}"
        );
        let html = render(|| rsx! { PlaylistTiles { listed: Some(Ok(vec![])) } });
        assert!(html.contains("Add to playlist"), "{html}");
    }

    #[test]
    fn only_songs_albums_films_and_episodes_go_in_a_playlist() {
        for kind in [
            ItemKind::Audio,
            ItemKind::Album,
            ItemKind::Movie,
            ItemKind::Episode,
        ] {
            assert!(listable(kind), "{kind:?}");
        }
        for kind in [
            ItemKind::Book,
            ItemKind::Series,
            ItemKind::Library,
            ItemKind::Person,
        ] {
            assert!(!listable(kind), "{kind:?}");
        }
        assert_eq!(
            added_line("Song A", "Road trip"),
            "Added Song A to Road trip."
        );
    }

    /// Play plays the list and only the list: the first song starts at the
    /// queue's head, so no album tail joins after the list's songs.
    #[test]
    fn play_queues_the_list_without_an_album_tail() {
        let list = [
            item(2, "Song B", ItemKind::Audio),
            item(3, "Song C", ItemKind::Audio),
            item(9, "Clip", ItemKind::Movie),
            item(1, "Song A", ItemKind::Audio),
        ];
        let (video, tracks) = play_tracks(&list, ItemKind::Audio);
        assert!(!video);
        let mut q = super::super::queue::Queue::default();
        q.play_next(tracks);
        // Song B's album goes on with Song C, which would follow the list.
        let album_after = [item(3, "Song C", ItemKind::Audio)];
        q.started(ItemRef::Real(2), Some(&album_after), 0);
        let ids: Vec<ItemRef> = q.upcoming().iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![ItemRef::Real(3), ItemRef::Real(1)]);
    }

    /// Play on a list whose first song is already playing: that song goes
    /// on and the list's rest follows it, the first not again.
    #[test]
    fn play_skips_the_first_song_when_it_is_already_playing() {
        let list = [
            item(2, "Song B", ItemKind::Audio),
            item(1, "Song A", ItemKind::Audio),
        ];
        let mut q = super::super::queue::Queue::default();
        q.started(ItemRef::Real(2), None, 0);
        let (_, tracks) = play_tracks(&list, ItemKind::Audio);
        queue_list(&mut q, tracks, Some(ItemRef::Real(2)), false);
        let ids: Vec<ItemRef> = q.upcoming().iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![ItemRef::Real(1)]);
        // Started once, but its player since closed: a new player takes the
        // list's first entry itself, so the whole list queues (CR #1618).
        let mut q = super::super::queue::Queue::default();
        q.started(ItemRef::Real(2), None, 0);
        let (_, tracks) = play_tracks(&list, ItemKind::Audio);
        queue_list(&mut q, tracks, None, false);
        assert_eq!(q.upcoming().len(), 2);
        q.started(ItemRef::Real(2), None, 0);
        let ids: Vec<ItemRef> = q.upcoming().iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![ItemRef::Real(1)], "the new player took it");
        // On the stage, but its start not yet told to the queue (another
        // song started last): the whole list queues, and the start takes
        // the first entry.
        let mut q = super::super::queue::Queue::default();
        q.started(ItemRef::Real(7), None, 0);
        let (_, tracks) = play_tracks(&list, ItemKind::Audio);
        queue_list(&mut q, tracks, Some(ItemRef::Real(2)), false);
        assert_eq!(q.upcoming().len(), 2, "kept until the start lands");
        // A film already in the compact player: the video queue never
        // records it as current, and its take is past, so it is left out.
        let films = [
            item(5, "Film A", ItemKind::Movie),
            item(6, "Film B", ItemKind::Movie),
        ];
        let mut q = super::super::queue::Queue::default();
        let (video, tracks) = play_tracks(&films, ItemKind::Movie);
        assert!(video);
        queue_list(&mut q, tracks, Some(ItemRef::Real(5)), true);
        let ids: Vec<ItemRef> = q.upcoming().iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![ItemRef::Real(6)]);
    }
}
