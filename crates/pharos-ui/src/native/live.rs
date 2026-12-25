//! Live updates from the server (017 US2, T050, ADR-0094): one `Events`
//! subscription per connection, resumed from the last `seq` after a
//! reconnect, that reloads the screens whose data an event changed.
//!
//! Screens reload by revision signals: `marks` (a user's watched or
//! favourite state, which the title, browse, person and home screens read)
//! and [`LibraryRev`] (what the library holds: home, browse and the library
//! buttons). Events are coalesced for [`COALESCE_MS`], and a user data event
//! that repeats a state already seen is ignored, so a playing song's
//! progress saves do not reload the page every few seconds.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use dioxus::prelude::*;
use futures_util::StreamExt as _;
use pharos_client::api::{ItemRef, NativeApi};
use pharos_client::events::{EventCursor, EventSubscription, PushEvent};

use super::platform;
use crate::views::scan_progress::{ScanCounts, ScanView};

/// How long events gather before one reload: a folder marked watched sends
/// one event per episode, and a scan sends a burst of library changes.
pub const COALESCE_MS: u32 = 750;

/// Item states remembered to tell a real change from a repeat. Past this the
/// memory starts again, which costs at most one extra reload.
const KNOWN_MAX: usize = 4096;

/// The topics the UI follows: watched marks, library changes, and scan
/// progress for Manage.
const TOPICS: [&str; 3] = ["userData", "library", "task"];

/// Bumped when the library changed, so screens listing it reload.
#[derive(Clone, Copy)]
pub struct LibraryRev(pub Signal<u32>);

/// Which revisions a batch of events moves.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Refresh {
    pub user_data: bool,
    pub library: bool,
}

impl Refresh {
    fn merge(&mut self, other: Refresh) {
        self.user_data |= other.user_data;
        self.library |= other.library;
    }

    pub fn any(self) -> bool {
        self.user_data || self.library
    }
}

/// The last watched, favourite and play count state seen for each item, and
/// whether it had a resume place: a place gained or lost (Remove from
/// Continue watching, its Undo, a first progress save) moves the resume
/// rails, while a place that only moves (a playing item's saves) does not.
#[derive(Debug, Default)]
pub struct Known(HashMap<ItemRef, (bool, bool, u32, bool)>);

impl Known {
    /// What `batch` changes, remembering its states.
    pub fn plan(&mut self, batch: &[PushEvent]) -> Refresh {
        let mut refresh = Refresh::default();
        for event in batch {
            match event {
                PushEvent::UserData {
                    id,
                    played,
                    favorite,
                    play_count,
                    position_ms,
                } => {
                    if self.0.len() >= KNOWN_MAX {
                        self.0.clear();
                    }
                    let state = (*played, *favorite, *play_count, *position_ms > 0);
                    // A place taken away from an unwatched item (a Remove
                    // from Continue watching) always reloads: a background
                    // flush can have given it a place again unannounced, so
                    // the remembered "no place" may be stale (CR).
                    let removed = !*played && *position_ms == 0;
                    if self.0.insert(*id, state) != Some(state) || removed {
                        refresh.user_data = true;
                    }
                }
                PushEvent::Library { .. } => refresh.library = true,
                PushEvent::Resync => {
                    self.0.clear();
                    refresh.user_data = true;
                    refresh.library = true;
                }
                PushEvent::Task { .. } | PushEvent::Groups => {}
            }
        }
        refresh
    }
}

/// Folds a batch's task events into `scan`, writing only when what Manage
/// shows changed.
fn follow_scan(scan: &mut Signal<ScanView>, batch: &[PushEvent]) {
    let mut next = scan.peek().clone();
    if fold_tasks(&mut next, batch) {
        scan.set(next);
    }
}

fn fold_tasks(view: &mut ScanView, batch: &[PushEvent]) -> bool {
    let mut changed = false;
    for event in batch {
        match event {
            PushEvent::Task {
                id,
                progress,
                state,
                counts,
            } => {
                let counts = ScanCounts {
                    added: counts.added,
                    changed: counts.changed,
                    removed: counts.removed,
                    failed_roots: counts.failed_roots,
                };
                changed |= view.apply(id, *progress, state, counts);
            }
            // Events were lost, the scan's end among them perhaps: a bar
            // left running would never finish.
            PushEvent::Resync => {
                if view.running.is_some() || !view.libraries.is_empty() {
                    view.running = None;
                    view.libraries.clear();
                    changed = true;
                }
            }
            PushEvent::UserData { .. } | PushEvent::Library { .. } | PushEvent::Groups => {}
        }
    }
    changed
}

/// Follows the server's events for as long as the app lives: subscribes on
/// each signed-in connection `api` brings, from where the last one stopped,
/// and bumps `marks` and `library` when an event changes what they cover.
pub fn use_live_updates(
    api: Signal<Option<NativeApi>>,
    marks: Signal<u32>,
    library: Signal<u32>,
    scan: Signal<ScanView>,
) {
    let cursor = use_hook(EventCursor::default);
    let held = use_hook(|| Rc::new(RefCell::new(None::<EventSubscription>)));
    let reload = use_coroutine(move |mut rx: UnboundedReceiver<Vec<PushEvent>>| {
        let (mut marks, mut library, mut scan) = (marks, library, scan);
        async move {
            let mut known = Known::default();
            while let Some(batch) = rx.next().await {
                follow_scan(&mut scan, &batch);
                let mut refresh = known.plan(&batch);
                platform::sleep_ms(COALESCE_MS).await;
                while let Ok(more) = rx.try_recv() {
                    follow_scan(&mut scan, &more);
                    refresh.merge(known.plan(&more));
                }
                if !refresh.any() {
                    continue;
                }
                platform::info(&format!(
                    "pharos: live reload user_data={} library={}",
                    refresh.user_data, refresh.library
                ));
                if refresh.user_data {
                    marks += 1;
                }
                if refresh.library {
                    library += 1;
                }
            }
        }
    });
    use_effect(move || {
        let Some(api) = api.read().clone() else {
            held.borrow_mut().take();
            return;
        };
        let (cursor, held) = (cursor.clone(), Rc::clone(&held));
        spawn(async move {
            let after = cursor.seq();
            let call = super::app::call("live", "subscribe");
            let made = api
                .subscribe_events(&call, &TOPICS, &cursor, move |batch| reload.send(batch))
                .await;
            match made {
                Ok(sub) => {
                    platform::info(&format!("pharos: live subscribed after_seq={after}"));
                    *held.borrow_mut() = Some(sub);
                }
                // A server from before push: the screens still load as before.
                Err(e) if e.is_unimplemented() => {
                    platform::info("pharos: live updates unavailable: server has no Events");
                }
                Err(e) => platform::warn(&format!(
                    "pharos: live subscribe failed after_seq={after} error={e}"
                )),
            }
        });
    });
}

/// The topic the Together page follows while it is open.
const GROUP_TOPICS: [&str; 1] = ["groups"];

/// Whether `batch` changes the list of groups: a groups event, or a resync
/// that may have lost one.
pub fn moves_group_list(batch: &[PushEvent]) -> bool {
    batch
        .iter()
        .any(|e| matches!(e, PushEvent::Groups | PushEvent::Resync))
}

/// Lists the groups again each time the server says they changed, for as
/// long as the calling screen is shown. Its own subscription, so the topic is
/// asked for only while someone looks at the list.
pub fn use_group_list_updates<T: 'static>(api: Signal<Option<NativeApi>>, groups: Resource<T>) {
    let held = use_hook(|| Rc::new(RefCell::new(None::<EventSubscription>)));
    // Each connection's attempt; a subscribe that answers after a newer one
    // started is dropped rather than replacing the live subscription.
    let attempt = use_hook(|| Rc::new(Cell::new(0u64)));
    let relist = use_coroutine(move |mut rx: UnboundedReceiver<Vec<PushEvent>>| {
        let mut groups = groups;
        async move {
            while let Some(batch) = rx.next().await {
                let mut moved = moves_group_list(&batch);
                platform::sleep_ms(COALESCE_MS).await;
                while let Ok(more) = rx.try_recv() {
                    moved |= moves_group_list(&more);
                }
                if moved {
                    platform::info("pharos: together relist cause=push");
                    groups.restart();
                }
            }
        }
    });
    use_effect(move || {
        let this = attempt.get().wrapping_add(1);
        attempt.set(this);
        let Some(api) = api.read().clone() else {
            held.borrow_mut().take();
            return;
        };
        let (held, attempt) = (Rc::clone(&held), Rc::clone(&attempt));
        spawn(async move {
            let call = super::app::call("together", "subscribe");
            let made = api
                .subscribe_events(
                    &call,
                    &GROUP_TOPICS,
                    &EventCursor::default(),
                    move |batch| {
                        relist.send(batch);
                    },
                )
                .await;
            if attempt.get() != this {
                return;
            }
            match made {
                Ok(sub) => {
                    platform::info("pharos: together subscribed topic=groups");
                    *held.borrow_mut() = Some(sub);
                    // A change between the first list and the subscription,
                    // or while reconnecting, sent no event: list again from
                    // the point the stream starts.
                    let mut groups = groups;
                    groups.restart();
                }
                // A server from before the topic (it refuses the name) or
                // before push: the list loads as before, without updates.
                Err(e) => {
                    platform::info(&format!("pharos: together live list unavailable error={e}"))
                }
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_groups_event_or_a_resync_moves_the_group_list() {
        assert!(moves_group_list(&[PushEvent::Groups]));
        assert!(moves_group_list(&[PushEvent::Resync]));
        assert!(!moves_group_list(&[PushEvent::Library {
            added: vec![],
            updated: vec![],
            removed: vec![],
        }]));
        assert!(!moves_group_list(&[]));
    }

    fn user_data(id: u64, played: bool, position_ms: u64) -> PushEvent {
        PushEvent::UserData {
            id: ItemRef::Real(id),
            played,
            favorite: false,
            position_ms,
            play_count: u32::from(played),
        }
    }

    #[test]
    fn a_new_state_reloads_and_a_repeat_does_not() {
        let mut known = Known::default();
        assert_eq!(
            known.plan(&[user_data(1, false, 1_000)]),
            Refresh {
                user_data: true,
                library: false
            }
        );
        // Progress saves of a playing item: only the position moved.
        assert!(!known.plan(&[user_data(1, false, 20_000)]).any());
        assert!(!known.plan(&[user_data(1, false, 40_000)]).any());
        // Finishing it flips the watched mark.
        assert!(known.plan(&[user_data(1, true, 0)]).user_data);
    }

    /// 051 FR-401 (CR): Remove from Continue watching on one device and its
    /// Undo each reload the rails on another, though watched, favourite and
    /// play count all stay. Disarm check: with the place left out of the
    /// remembered state, neither reloads.
    #[test]
    fn a_place_gained_or_lost_reloads() {
        let mut known = Known::default();
        known.plan(&[user_data(1, false, 1_200_000)]);
        assert!(known.plan(&[user_data(1, false, 0)]).user_data, "removed");
        // Removed again after a place came back unannounced: reloads.
        assert!(
            known.plan(&[user_data(1, false, 0)]).user_data,
            "removed again"
        );
        assert!(
            known.plan(&[user_data(1, false, 1_200_000)]).user_data,
            "undone"
        );
    }

    #[test]
    fn a_library_change_reloads_the_library_only() {
        let mut known = Known::default();
        let refresh = known.plan(&[PushEvent::Library {
            added: vec![ItemRef::Real(9)],
            updated: vec![],
            removed: vec![],
        }]);
        assert_eq!(
            refresh,
            Refresh {
                user_data: false,
                library: true
            }
        );
    }

    #[test]
    fn a_resync_reloads_everything_and_forgets_states() {
        let mut known = Known::default();
        known.plan(&[user_data(1, true, 0)]);
        let refresh = known.plan(&[PushEvent::Resync]);
        assert!(refresh.user_data && refresh.library);
        // Forgotten: the same state counts as new again.
        assert!(known.plan(&[user_data(1, true, 0)]).user_data);
    }

    #[test]
    fn task_events_move_the_scan_view() {
        let mut view = ScanView::default();
        let task = |progress, state: &str, added| PushEvent::Task {
            id: crate::views::scan_progress::LIBRARY_SCAN_TASK.into(),
            progress,
            state: state.into(),
            counts: pharos_client::events::TaskCounts {
                added,
                ..Default::default()
            },
        };
        assert!(fold_tasks(&mut view, &[task(0.3, "running", 0)]));
        assert_eq!(view.running, Some(0.3));
        assert!(!fold_tasks(&mut view, &[user_data(1, true, 0)]));
        assert!(fold_tasks(&mut view, &[task(1.0, "done", 2)]));
        assert_eq!(view.last.map(|r| r.counts.added), Some(2));
    }

    /// Disarm check: with "task" dropped from TOPICS the server never sends
    /// scan events and Manage shows no bar.
    #[test]
    fn the_ui_subscribes_to_scan_progress() {
        assert!(TOPICS.contains(&"task"));
    }

    #[test]
    fn a_resync_ends_a_running_bar_and_keeps_the_last_result() {
        let mut view = ScanView::default();
        let task = |progress, state: &str| PushEvent::Task {
            id: crate::views::scan_progress::LIBRARY_SCAN_TASK.into(),
            progress,
            state: state.into(),
            counts: pharos_client::events::TaskCounts::default(),
        };
        fold_tasks(&mut view, &[task(1.0, "done"), task(0.2, "running")]);
        assert!(fold_tasks(&mut view, &[PushEvent::Resync]));
        assert_eq!(view.running, None);
        assert!(view.last.is_some());
        assert!(!fold_tasks(&mut view, &[PushEvent::Resync]));
    }

    #[test]
    fn task_progress_reloads_nothing() {
        let mut known = Known::default();
        let refresh = known.plan(&[PushEvent::Task {
            id: "lib".into(),
            progress: 0.5,
            state: "running".into(),
            counts: Default::default(),
        }]);
        assert!(!refresh.any());
    }
}
