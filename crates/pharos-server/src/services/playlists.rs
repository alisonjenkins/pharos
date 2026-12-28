//! A user's hand-made playlists for the native API (spec 051 FR-404). The
//! store and the ownership rule are T70's, shared with the Jellyfin
//! `/Playlists` controller: a playlist the user may not read or change
//! answers as one that does not exist.
//!
//! Every call counts once in `pharos_playlist_total{action,outcome}` and a
//! refusal logs the offending value.

use pharos_core::{
    DomainError, MediaId, MediaItem, MediaKind, MediaStore, Playlist, PlaylistStore, User,
    UserDataStore, UserItemData,
};
use pharos_jellyfin_api::dto::WireId;

use crate::services::access::{check_item, check_playlist, retain_visible, PlaylistAccess};
use crate::state::AppState;

/// The most entries one playlist holds.
pub const MAX_PLAYLIST_ENTRIES: usize = 1000;
/// The longest playlist name, in characters.
pub const MAX_PLAYLIST_NAME_CHARS: usize = 128;

/// Why a playlist call did nothing.
#[derive(Debug)]
pub enum PlaylistError {
    /// No playlist by that id that this user may use, or no such entry.
    NotFound(&'static str),
    /// An argument is unusable; names it.
    Invalid(&'static str),
    /// The store failed.
    Store(pharos_core::DomainError),
}

impl PlaylistError {
    /// The `outcome` label of `pharos_playlist_total`.
    pub fn outcome(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "not_found",
            Self::Invalid("name") => "invalid_name",
            Self::Invalid("items") => "invalid_items",
            Self::Invalid(_) => "invalid",
            Self::Store(_) => "store_error",
        }
    }
}

/// What `action` (a stable label) ended as, counted and, if refused, logged
/// with `detail` naming the value.
fn record<T>(
    action: &'static str,
    user: &User,
    detail: &str,
    result: Result<T, PlaylistError>,
) -> Result<T, PlaylistError> {
    let outcome = match &result {
        Ok(_) => "ok",
        Err(e) => e.outcome(),
    };
    metrics::counter!("pharos_playlist_total", "action" => action, "outcome" => outcome)
        .increment(1);
    match &result {
        Ok(_) => tracing::info!(action, user.id = %user.id.0, detail, "playlist changed"),
        Err(PlaylistError::Store(e)) => {
            tracing::warn!(action, user.id = %user.id.0, detail, error = %e, "playlist call failed")
        }
        Err(e) => tracing::info!(
            action,
            user.id = %user.id.0,
            detail,
            reason = e.outcome(),
            "playlist call refused"
        ),
    }
    result
}

/// A playlist as listed: how many entries the user may open, and the first
/// such entry, for its tile.
pub struct Listed {
    pub playlist: Playlist,
    pub count: u32,
    pub art: Option<(MediaItem, UserItemData)>,
}

fn owner(user: &User) -> String {
    user.id.0.simple().to_string()
}

fn store<T>(r: pharos_core::DomainResult<T>) -> Result<T, PlaylistError> {
    r.map_err(PlaylistError::Store)
}

/// The playlist `id` names, if `user` may `access` it.
async fn playlist_for(
    state: &AppState,
    user: &User,
    id: &str,
    access: PlaylistAccess,
) -> Result<Playlist, PlaylistError> {
    let id = crate::api::jellyfin::items::canonical_wire_id(id).into_owned();
    match store(state.stores.playlist_by_wire_id(&id).await)? {
        // Only the user's own, as `list` shows (CR #1618): Jellyfin's rule
        // also lets anyone read an unowned or orphaned playlist and an
        // administrator change one, which the native contract does not
        // offer.
        Some(p)
            if p.owner_user_id.as_deref() == Some(owner(user).as_str())
                && check_playlist(state, user, &p, access, "playlist").await =>
        {
            Ok(p)
        }
        _ => Err(PlaylistError::NotFound("playlist")),
    }
}

/// The entries of `playlist` that `user` may open, in order, with their items.
async fn visible_entries(
    state: &AppState,
    user: &User,
    playlist: &Playlist,
) -> Result<Vec<(String, MediaItem)>, PlaylistError> {
    let entries = store(state.stores.playlist_entries(&playlist.wire_id).await)?;
    let mut resolved = Vec::with_capacity(entries.len());
    for e in entries {
        // A dangling entry (its file was removed) is left out; a store
        // that fails is an error, not a shorter playlist.
        match state.stores.get(e.item_id).await {
            Ok(item) => resolved.push((e.entry_id, item)),
            Err(pharos_core::DomainError::NotFound(_)) => {}
            Err(other) => return Err(PlaylistError::Store(other)),
        }
    }
    retain_visible(state, user, &mut resolved, |r| r.1.id, "playlist")
        .await
        .map_err(|hidden| match hidden {
            // The playlist is there; a check on what it holds could not
            // finish. Unavailable, not missing.
            crate::services::access::ItemHidden::Unavailable(detail) => {
                PlaylistError::Store(pharos_core::DomainError::Backend(detail))
            }
            _ => PlaylistError::NotFound("playlist"),
        })?;
    Ok(resolved)
}

async fn listed(
    state: &AppState,
    user: &User,
    playlist: Playlist,
) -> Result<Listed, PlaylistError> {
    let entries = visible_entries(state, user, &playlist).await?;
    let count = u32::try_from(entries.len()).unwrap_or(u32::MAX);
    let art = match entries.into_iter().next() {
        Some((_, item)) => {
            let data = store(state.stores.get_user_data(user.id, item.id).await)?;
            Some((item, data))
        }
        None => None,
    };
    Ok(Listed {
        playlist,
        count,
        art,
    })
}

/// The summary after a write that has committed. A failure to read it back
/// must not report the write as failed (a retry would add the songs again),
/// so it falls back to what the write itself knows, with no art, and says so
/// in the log.
async fn listed_after_write(
    state: &AppState,
    user: &User,
    action: &'static str,
    playlist: Playlist,
) -> Listed {
    match listed(state, user, playlist.clone()).await {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!(
                action,
                user.id = %user.id.0,
                playlist = %playlist.wire_id,
                error = ?e,
                "playlist changed, summary unavailable"
            );
            metrics::counter!("pharos_playlist_summary_unavailable_total", "action" => action)
                .increment(1);
            // No count: the store's would include entries this user may
            // not see (CR). The client reloads the list it shows anyway.
            Listed {
                playlist,
                count: 0,
                art: None,
            }
        }
    }
}

/// The user's own playlists, by name.
pub async fn list(state: &AppState, user: &User) -> Result<Vec<Listed>, PlaylistError> {
    let result = async {
        let mine = store(state.stores.playlists_for_owner(Some(&owner(user))).await)?;
        let mut out = Vec::with_capacity(mine.len());
        for p in mine {
            // Only the user's own: server-owned rows are Jellyfin's.
            if p.owner_user_id.as_deref() != Some(owner(user).as_str()) {
                continue;
            }
            out.push(listed(state, user, p).await?);
        }
        Ok(out)
    }
    .await;
    let detail = match &result {
        Ok(l) => format!("count={}", l.len()),
        Err(_) => String::new(),
    };
    record("list", user, &detail, result)
}

/// The media ids `items` stand for, in order: an album gives its songs.
/// Refused whole if any is a book, one the user may not open, or the total
/// passes `room`.
async fn resolve_items(
    state: &AppState,
    user: &User,
    items: &[WireId],
    room: usize,
) -> Result<Vec<MediaId>, (PlaylistError, String)> {
    let invalid = |why: String| (PlaylistError::Invalid("items"), why);
    let mut out = Vec::new();
    for id in items {
        match *id {
            WireId::Real(id) => {
                if check_item(state, user, id, "playlist").await.is_err() {
                    return Err(invalid(format!("item={id} reason=hidden")));
                }
                let item = state.stores.get(id).await.map_err(|e| match e {
                    // A store that fails is not a bad item (CR #1618).
                    DomainError::NotFound(_) => invalid(format!("item={id} reason=not_found")),
                    e => (
                        PlaylistError::Store(e),
                        format!("item={id} reason=store_failed"),
                    ),
                })?;
                if item.kind == MediaKind::Book {
                    return Err(invalid(format!("item={id} reason=book")));
                }
                out.push(id);
            }
            synth @ WireId::Synth(_) => {
                // Only an album expands: a series or season would give no
                // songs, and an unknown id nothing, both read as added (CR).
                if !crate::services::user_data::is_album(state, &synth.to_string()).await {
                    return Err(invalid(format!("item={synth} reason=not_album")));
                }
                let songs =
                    crate::services::user_data::folder_items(state, user, &synth.to_string())
                        .await
                        .map_err(|_| invalid(format!("item={synth} reason=folder")))?;
                // Disc, then track: the cached list is in id order, which
                // can put disc 2 ahead of disc 1.
                let mut songs: Vec<&MediaItem> = songs
                    .iter()
                    .filter(|i| i.kind == MediaKind::Audio)
                    .collect();
                // An album whose every song this user may not open adds
                // nothing: refused, not answered as a change (CR #1618).
                if songs.is_empty() {
                    return Err(invalid(format!("item={synth} reason=no_visible_songs")));
                }
                songs.sort_by_key(|i| {
                    (
                        i.probe.disc_number.unwrap_or(1),
                        i.probe.track_number.unwrap_or(u32::MAX),
                    )
                });
                out.extend(songs.iter().map(|i| i.id));
            }
        }
        if out.len() > room {
            return Err(invalid(format!(
                "entries={} max={MAX_PLAYLIST_ENTRIES}",
                out.len()
            )));
        }
    }
    Ok(out)
}

/// A new playlist named `name` holding `items`.
pub async fn create(
    state: &AppState,
    user: &User,
    name: &str,
    items: &[WireId],
) -> Result<Listed, PlaylistError> {
    let name = name.trim();
    let chars = name.chars().count();
    if name.is_empty() || chars > MAX_PLAYLIST_NAME_CHARS {
        return record(
            "create",
            user,
            &format!("name_chars={chars}"),
            Err(PlaylistError::Invalid("name")),
        );
    }
    let ids = match resolve_items(state, user, items, MAX_PLAYLIST_ENTRIES).await {
        Ok(ids) => ids,
        Err((e, why)) => return record("create", user, &why, Err(e)),
    };
    let media_type = media_type_of(state, &ids).await;
    let result = async {
        let p = store(
            state
                .stores
                .create_playlist(name, Some(&owner(user)), media_type, &ids)
                .await,
        )?;
        Ok(listed_after_write(state, user, "create", p).await)
    }
    .await;
    record("create", user, &format!("entries={}", ids.len()), result)
}

/// `Audio` when every item is a song, else `Video` (Jellyfin's `MediaType`).
async fn media_type_of(state: &AppState, ids: &[MediaId]) -> &'static str {
    for id in ids {
        if let Ok(item) = state.stores.get(*id).await {
            if item.kind != MediaKind::Audio {
                return "Video";
            }
        }
    }
    "Audio"
}

/// The playlist's entries the user may open, in order, with their state.
pub async fn entries(
    state: &AppState,
    user: &User,
    id: &str,
) -> Result<Vec<(String, MediaItem, UserItemData)>, PlaylistError> {
    let result = async {
        let p = playlist_for(state, user, id, PlaylistAccess::Read).await?;
        let rows = visible_entries(state, user, &p).await?;
        let ids: Vec<MediaId> = rows.iter().map(|(_, i)| i.id).collect();
        let data = store(state.stores.user_data_bulk(user.id, &ids).await)?;
        Ok(rows
            .into_iter()
            .zip(data)
            .map(|((entry, item), d)| (entry, item, d))
            .collect())
    }
    .await;
    record("entries", user, &format!("playlist={id}"), result)
}

/// Adds `items` to the end of playlist `id`.
pub async fn add(
    state: &AppState,
    user: &User,
    id: &str,
    items: &[WireId],
) -> Result<Listed, PlaylistError> {
    let p = match playlist_for(state, user, id, PlaylistAccess::Write).await {
        Ok(p) => p,
        Err(e) => return record("add", user, &format!("playlist={id}"), Err(e)),
    };
    // An early count, to bound how far an album expands; the store's append
    // checks the cap again in the transaction that writes.
    let held = match store(state.stores.playlist_entries(&p.wire_id).await) {
        Ok(e) => e.len(),
        Err(e) => return record("add", user, &format!("playlist={id}"), Err(e)),
    };
    let room = MAX_PLAYLIST_ENTRIES.saturating_sub(held);
    let ids = match resolve_items(state, user, items, room).await {
        Ok(ids) => ids,
        Err((e, why)) => {
            return record(
                "add",
                user,
                &format!("playlist={id} held={held} {why}"),
                Err(e),
            )
        }
    };
    let result = async {
        // The count and the append run in one transaction that locks the
        // playlist, so two adds, from this server or another sharing the
        // store, never both take the last slots (CR).
        let cap = MAX_PLAYLIST_ENTRIES as u64;
        match store(
            state
                .stores
                .add_playlist_items_within(&p.wire_id, &ids, cap)
                .await,
        )? {
            Some(Ok(_)) => {}
            Some(Err(held_now)) => {
                tracing::info!(playlist = %p.wire_id, held = held_now, adding = ids.len(), "playlist add refused, it would pass the cap");
                return Err(PlaylistError::Invalid("items"));
            }
            None => return Err(PlaylistError::NotFound("playlist")),
        }
        Ok(listed_after_write(state, user, "add", p).await)
    }
    .await;
    record(
        "add",
        user,
        &format!("playlist={id} added={}", ids.len()),
        result,
    )
}

/// Takes the entries `entry_ids` out of playlist `id`.
pub async fn remove(
    state: &AppState,
    user: &User,
    id: &str,
    entry_ids: &[String],
) -> Result<Listed, PlaylistError> {
    let result = async {
        let p = playlist_for(state, user, id, PlaylistAccess::Write).await?;
        match store(
            state
                .stores
                .remove_playlist_entries(&p.wire_id, entry_ids)
                .await,
        )? {
            Some(_) => Ok(listed_after_write(state, user, "remove", p).await),
            None => Err(PlaylistError::NotFound("playlist")),
        }
    }
    .await;
    record(
        "remove",
        user,
        &format!("playlist={id} entries={}", entry_ids.len()),
        result,
    )
}

/// Moves entry `entry_id` of playlist `id` to `index`.
pub async fn move_entry(
    state: &AppState,
    user: &User,
    id: &str,
    entry_id: &str,
    index: u32,
) -> Result<Listed, PlaylistError> {
    let result = async {
        let p = playlist_for(state, user, id, PlaylistAccess::Write).await?;
        let index = usize::try_from(index).unwrap_or(usize::MAX);
        // `index` counts the entries the user sees; the store counts every
        // stored row, hidden and dangling ones too.
        let stored: Vec<String> = store(state.stores.playlist_entries(&p.wire_id).await)?
            .into_iter()
            .map(|e| e.entry_id)
            .collect();
        let visible: Vec<String> = visible_entries(state, user, &p)
            .await?
            .into_iter()
            .map(|(entry, _)| entry)
            .collect();
        if !visible.iter().any(|e| e == entry_id) {
            return Err(PlaylistError::NotFound("entry"));
        }
        let to = stored_index(&stored, &visible, entry_id, index);
        match store(
            state
                .stores
                .move_playlist_entry(&p.wire_id, entry_id, to)
                .await,
        )? {
            None => Err(PlaylistError::NotFound("playlist")),
            Some(false) => Err(PlaylistError::NotFound("entry")),
            Some(true) => Ok(listed_after_write(state, user, "move", p).await),
        }
    }
    .await;
    record(
        "move",
        user,
        &format!("playlist={id} entry={entry_id} index={index}"),
        result,
    )
}

/// Where in the stored rows (after `moving` is taken out) the entry goes so
/// that it lands at `index` among the `visible` ones: just before the
/// visible entry it should precede, or just after the last visible one.
/// Hidden rows keep their places.
pub fn stored_index(stored: &[String], visible: &[String], moving: &str, index: usize) -> usize {
    let rest: Vec<&String> = stored.iter().filter(|e| *e != moving).collect();
    let others: Vec<&String> = visible.iter().filter(|e| *e != moving).collect();
    let at = |anchor: &String| rest.iter().position(|e| *e == anchor);
    match others.get(index) {
        Some(before) => at(before).unwrap_or(rest.len()),
        None => others
            .last()
            .and_then(|last| at(last))
            .map_or(rest.len(), |i| i + 1),
    }
}

/// Deletes playlist `id`.
pub async fn delete(state: &AppState, user: &User, id: &str) -> Result<(), PlaylistError> {
    let result = async {
        let p = playlist_for(state, user, id, PlaylistAccess::Write).await?;
        match store(state.stores.delete_playlist(&p.wire_id).await)? {
            Some(()) => Ok(()),
            None => Err(PlaylistError::NotFound("playlist")),
        }
    }
    .await;
    record("delete", user, &format!("playlist={id}"), result)
}

#[cfg(test)]
mod tests {
    use super::stored_index;

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    /// Stored [H, A, B] with H hidden shows [A, B]: Move A down (to 1)
    /// lands after B, and Move B up (to 0) lands before A, H untouched.
    #[test]
    fn a_visible_index_skips_hidden_rows() {
        let stored = ids(&["H", "A", "B"]);
        let visible = ids(&["A", "B"]);
        // Without A: [H, B]; after B is stored index 2.
        assert_eq!(stored_index(&stored, &visible, "A", 1), 2);
        // Without B: [H, A]; before A is stored index 1, H stays first.
        assert_eq!(stored_index(&stored, &visible, "B", 0), 1);
        // A hidden row between keeps its place: [A, H, B, C].
        let stored = ids(&["A", "H", "B", "C"]);
        let visible = ids(&["A", "B", "C"]);
        assert_eq!(stored_index(&stored, &visible, "C", 1), 2);
        assert_eq!(stored_index(&stored, &visible, "A", 9), 3);
    }
}
