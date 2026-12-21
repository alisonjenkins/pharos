//! `Playlists`: the signed-in user's hand-made playlists (051 FR-404). Each
//! method calls one `services::playlists` function and encodes its answer.

use std::rc::Rc;

use pharos_api::pharos_capnp::{done, playlist_info, playlists as wire};
use pharos_api::{server, Denial};
use pharos_core::{MediaItem, UserItemData};
use pharos_jellyfin_api::dto::WireId;

use super::library::{read_item_id, write_item, SummaryFacts};
use super::session::Session;
use crate::services::playlists::{self, Listed, PlaylistError};
use crate::state::AppState;

pub(super) struct Playlists {
    session: Rc<Session>,
}

impl Playlists {
    pub(super) fn new(session: Rc<Session>) -> Self {
        Self { session }
    }
}

fn denial(e: &PlaylistError) -> Denial {
    match e {
        PlaylistError::NotFound(what) => Denial::NotFound { what },
        PlaylistError::Invalid(field) => Denial::Invalid { field },
        PlaylistError::Store(_) => Denial::Unavailable {
            dependency: "store",
        },
    }
}

fn read_ids(
    list: capnp::struct_list::Reader<'_, pharos_api::pharos_capnp::item_id::Owned>,
) -> Result<Vec<WireId>, capnp::Error> {
    list.iter().map(read_item_id).collect()
}

fn summary(
    out: pharos_api::pharos_capnp::item_summary::Builder<'_>,
    state: &AppState,
    facts: &SummaryFacts,
    item: &MediaItem,
    data: UserItemData,
) {
    write_item(
        out,
        item,
        data,
        &state.server_id,
        &state.image_tag_key,
        facts,
    );
}

fn write_info(
    mut out: playlist_info::Builder<'_>,
    state: &AppState,
    facts: &SummaryFacts,
    listed: &Listed,
) {
    out.set_id(listed.playlist.wire_id.as_str());
    out.set_name(listed.playlist.name.as_str());
    out.set_count(listed.count);
    if let Some((item, data)) = &listed.art {
        summary(out.init_art(), state, facts, item, *data);
    }
}

fn write_one(
    out: pharos_api::pharos_capnp::playlist_result::Builder<'_>,
    state: &AppState,
    result: Result<Listed, PlaylistError>,
) {
    match result {
        Ok(listed) => write_info(
            out.init_playlist(),
            state,
            &SummaryFacts::of(state),
            &listed,
        ),
        Err(e) => denial(&e).write(out.init_error()),
    }
}

impl server::playlists::Handler for Playlists {
    async fn list(
        self: Rc<Self>,
        _params: wire::ListParams,
        results: &mut wire::ListResults,
    ) -> Result<(), capnp::Error> {
        let out = results.get().init_result();
        let user = match self.session.current_user().await {
            Ok(user) => user,
            Err(d) => {
                d.write(out.init_error());
                return Ok(());
            }
        };
        let state = &self.session.state;
        match playlists::list(state, &user).await {
            Ok(all) => {
                let facts = SummaryFacts::of(state);
                let mut list = out.init_playlists(u32::try_from(all.len()).unwrap_or(u32::MAX));
                for (i, listed) in (0..list.len()).zip(&all) {
                    write_info(list.reborrow().get(i), state, &facts, listed);
                }
            }
            Err(e) => denial(&e).write(out.init_error()),
        }
        Ok(())
    }

    async fn create(
        self: Rc<Self>,
        params: wire::CreateParams,
        results: &mut wire::CreateResults,
    ) -> Result<(), capnp::Error> {
        let params = params.get()?;
        let name = params.get_name()?.to_str()?.to_owned();
        let items = read_ids(params.get_items()?)?;
        let result = match self.session.current_user().await {
            Ok(user) => playlists::create(&self.session.state, &user, &name, &items).await,
            Err(d) => {
                d.write(results.get().init_result().init_error());
                return Ok(());
            }
        };
        write_one(results.get().init_result(), &self.session.state, result);
        Ok(())
    }

    async fn entries(
        self: Rc<Self>,
        params: wire::EntriesParams,
        results: &mut wire::EntriesResults,
    ) -> Result<(), capnp::Error> {
        let id = params.get()?.get_id()?.to_str()?.to_owned();
        let out = results.get().init_result();
        let user = match self.session.current_user().await {
            Ok(user) => user,
            Err(d) => {
                d.write(out.init_error());
                return Ok(());
            }
        };
        let state = &self.session.state;
        match playlists::entries(state, &user, &id).await {
            Ok(rows) => {
                let facts = SummaryFacts::of(state);
                let mut list = out.init_entries(u32::try_from(rows.len()).unwrap_or(u32::MAX));
                for (i, (entry, item, data)) in (0..list.len()).zip(&rows) {
                    let mut e = list.reborrow().get(i);
                    e.set_entry_id(entry.as_str());
                    summary(e.init_item(), state, &facts, item, *data);
                }
            }
            Err(e) => denial(&e).write(out.init_error()),
        }
        Ok(())
    }

    async fn add(
        self: Rc<Self>,
        params: wire::AddParams,
        results: &mut wire::AddResults,
    ) -> Result<(), capnp::Error> {
        let params = params.get()?;
        let id = params.get_id()?.to_str()?.to_owned();
        let items = read_ids(params.get_items()?)?;
        let result = match self.session.current_user().await {
            Ok(user) => playlists::add(&self.session.state, &user, &id, &items).await,
            Err(d) => {
                d.write(results.get().init_result().init_error());
                return Ok(());
            }
        };
        write_one(results.get().init_result(), &self.session.state, result);
        Ok(())
    }

    async fn remove(
        self: Rc<Self>,
        params: wire::RemoveParams,
        results: &mut wire::RemoveResults,
    ) -> Result<(), capnp::Error> {
        let params = params.get()?;
        let id = params.get_id()?.to_str()?.to_owned();
        let entry_ids = params
            .get_entry_ids()?
            .iter()
            .map(|t| Ok(t?.to_str()?.to_owned()))
            .collect::<Result<Vec<_>, capnp::Error>>()?;
        let result = match self.session.current_user().await {
            Ok(user) => playlists::remove(&self.session.state, &user, &id, &entry_ids).await,
            Err(d) => {
                d.write(results.get().init_result().init_error());
                return Ok(());
            }
        };
        write_one(results.get().init_result(), &self.session.state, result);
        Ok(())
    }

    async fn move_entry(
        self: Rc<Self>,
        params: wire::MoveEntryParams,
        results: &mut wire::MoveEntryResults,
    ) -> Result<(), capnp::Error> {
        let params = params.get()?;
        let id = params.get_id()?.to_str()?.to_owned();
        let entry = params.get_entry_id()?.to_str()?.to_owned();
        let index = params.get_index();
        let result = match self.session.current_user().await {
            Ok(user) => playlists::move_entry(&self.session.state, &user, &id, &entry, index).await,
            Err(d) => {
                d.write(results.get().init_result().init_error());
                return Ok(());
            }
        };
        write_one(results.get().init_result(), &self.session.state, result);
        Ok(())
    }

    async fn delete(
        self: Rc<Self>,
        params: wire::DeleteParams,
        results: &mut wire::DeleteResults,
    ) -> Result<(), capnp::Error> {
        let id = params.get()?.get_id()?.to_str()?.to_owned();
        let mut out: done::Builder<'_> = results.get().init_result();
        let result = match self.session.current_user().await {
            Ok(user) => playlists::delete(&self.session.state, &user, &id).await,
            Err(d) => {
                d.write(out.init_error());
                return Ok(());
            }
        };
        match result {
            Ok(()) => out.set_ok(()),
            Err(e) => denial(&e).write(out.init_error()),
        }
        Ok(())
    }
}
