//! `UserData`: a signed-in user's played and favourite state. Each method
//! calls one `services::user_data` function and encodes its answer (US5).

use std::rc::Rc;

use pharos_api::pharos_capnp::{
    annotation as wire_annotation, new_annotation, user_data as wire, user_state_result,
    AnnotationKind as WireKind, ProgressVerdict,
};
use pharos_api::{server, Denial};
use pharos_core::{Annotation, AnnotationKind, ReadPosition, UserItemData};
use pharos_jellyfin_api::dto::WireId;

use super::library::{
    item_denial, read_item_id, set_item_id, wire_denial, write_read_state, write_user_state,
};
use super::session::Session;
use crate::services::annotations::{self, Action, AnnotationError, Draft, Place, Surface};
use crate::services::library::DetailError;
use crate::services::offline_progress::{self, RecordError, Verdict};
use crate::services::user_data::{self, Mark, ReadError, ResumeError};

pub(super) struct UserData {
    session: Rc<Session>,
}

impl UserData {
    pub(super) fn new(session: Rc<Session>) -> Self {
        Self { session }
    }
}

impl server::user_data::Handler for UserData {
    async fn set_played(
        self: Rc<Self>,
        params: wire::SetPlayedParams,
        results: &mut wire::SetPlayedResults,
    ) -> Result<(), capnp::Error> {
        let params = params.get()?;
        let (id, played) = (read_item_id(params.get_id()?)?, params.get_played());
        let written = match (self.session.current_user().await, id) {
            (Err(denial), _) => Err(denial),
            (Ok(user), WireId::Real(id)) => {
                user_data::set_played(&self.session.state, &user, id, played)
                    .await
                    .map(|(_, data)| data)
                    .map_err(|e| item_denial(id, &e, "set_played"))
            }
            // A series or season: every episode in it the user may see.
            (Ok(user), synth @ WireId::Synth(_)) => user_data::set_folder(
                &self.session.state,
                &user,
                &synth.to_string(),
                Mark::Played(played),
            )
            .await
            .map_err(|e| wire_denial(synth, &e, "set_played")),
        };
        write_result(results.get().init_result(), written);
        Ok(())
    }

    async fn set_favorite(
        self: Rc<Self>,
        params: wire::SetFavoriteParams,
        results: &mut wire::SetFavoriteResults,
    ) -> Result<(), capnp::Error> {
        let params = params.get()?;
        let (id, favorite) = (read_item_id(params.get_id()?)?, params.get_favorite());
        let written = match (self.session.current_user().await, id) {
            (Err(denial), _) => Err(denial),
            (Ok(user), WireId::Real(id)) => {
                user_data::set_favorite(&self.session.state, &user, id, favorite)
                    .await
                    .map(|(_, data)| data)
                    .map_err(|e| item_denial(id, &e, "set_favorite"))
            }
            (Ok(user), synth @ WireId::Synth(_)) => user_data::set_folder(
                &self.session.state,
                &user,
                &synth.to_string(),
                Mark::Favorite(favorite),
            )
            .await
            .map_err(|e| wire_denial(synth, &e, "set_favorite")),
        };
        write_result(results.get().init_result(), written);
        Ok(())
    }

    async fn set_read_position(
        self: Rc<Self>,
        params: wire::SetReadPositionParams,
        results: &mut wire::SetReadPositionResults,
    ) -> Result<(), capnp::Error> {
        let params = params.get()?;
        let id = read_item_id(params.get_id()?)?;
        let locator = params.get_locator()?.to_str()?;
        let fraction = params.get_fraction();
        let read_at_ms = params.get_read_at();
        let written = match (self.session.current_user().await, id) {
            (Err(denial), _) => Err(denial),
            (Ok(user), WireId::Real(id)) => user_data::set_read_position(
                &self.session.state,
                &user,
                id,
                locator,
                fraction,
                read_at_ms,
            )
            .await
            .map(|(_, data, position, _)| (data, Some(position)))
            .map_err(|e| match e {
                ReadError::Refused(refusal) => Denial::Invalid {
                    field: refusal.field(),
                },
                ReadError::Item(e) => item_denial(id, &e, "set_read_position"),
            }),
            // A series, season or album is never a book.
            (Ok(_), synth @ WireId::Synth(_)) => {
                tracing::info!(item.id = %synth, reason = "not_book", "read position refused, nothing stored");
                metrics::counter!("pharos_read_position_total", "outcome" => "not_book")
                    .increment(1);
                Err(Denial::Invalid { field: "id" })
            }
        };
        let out = results.get().init_result();
        match written {
            Ok((data, position)) => write_state(out.init_state(), data, position.as_ref()),
            Err(denial) => denial.write(out.init_error()),
        }
        Ok(())
    }

    async fn set_resume_position(
        self: Rc<Self>,
        params: wire::SetResumePositionParams,
        results: &mut wire::SetResumePositionResults,
    ) -> Result<(), capnp::Error> {
        let params = params.get()?;
        let id = read_item_id(params.get_id()?)?;
        let position_ms = params.get_position_ms();
        // An Undo names the removal it reverses; it may land only over the
        // row that removal left: no position, the same last played, played
        // flag and play count.
        let undo = if params.has_undo() {
            let undo = params.get_undo()?;
            Some(pharos_core::ResumeMark {
                position_ticks: 0,
                last_played_at: undo.get_last_played_at(),
                played: undo.get_played(),
                play_count: undo.get_play_count(),
            })
        } else {
            None
        };
        let written = match (self.session.current_user().await, id) {
            (Err(denial), _) => Err(denial),
            (Ok(user), WireId::Real(id)) => {
                user_data::set_resume_position(&self.session.state, &user, id, position_ms, undo)
                    .await
                    .map(|(_, data, replaced)| (data, replaced))
                    .map_err(|e| match e {
                        ResumeError::Refused(user_data::ResumeRefusal::MovedOn) => {
                            Denial::NotPermitted { what: "moved_on" }
                        }
                        ResumeError::Refused(refusal) => {
                            let field = match refusal {
                                user_data::ResumeRefusal::Book => "id",
                                // A set with no removal names none.
                                user_data::ResumeRefusal::NeedsUndo => "undo",
                                _ => "positionMs",
                            };
                            Denial::Invalid { field }
                        }
                        ResumeError::Item(e) => item_denial(id, &e, "set_resume_position"),
                    })
            }
            // A series, season or album has no position of its own.
            (Ok(_), synth @ WireId::Synth(_)) => {
                tracing::info!(item.id = %synth, position_ms, reason = "folder", "resume position refused, nothing stored");
                metrics::counter!("pharos_resume_removed_total", "outcome" => "refused_folder")
                    .increment(1);
                Err(Denial::Invalid { field: "id" })
            }
        };
        let out = results.get().init_result();
        match written {
            Ok((data, replaced)) => {
                let mut set = out.init_set();
                write_user_state(set.reborrow().init_state(), data);
                let mut removal = set.init_removal();
                removal.set_position_ms(replaced.position_ticks / 10_000);
                removal.set_last_played_at(replaced.last_played_at);
                removal.set_played(replaced.played);
                removal.set_play_count(replaced.play_count);
            }
            Err(denial) => denial.write(out.init_error()),
        }
        Ok(())
    }

    async fn record_progress(
        self: Rc<Self>,
        params: wire::RecordProgressParams,
        results: &mut wire::RecordProgressResults,
    ) -> Result<(), capnp::Error> {
        let params = params.get()?;
        let id = read_item_id(params.get_id()?)?;
        let (position_ms, finished, at_ms, record_id) = (
            params.get_position_ms(),
            params.get_finished(),
            params.get_at(),
            params.get_record_id(),
        );
        let recorded = match (self.session.current_user().await, id) {
            (Err(denial), _) => Err(denial),
            (Ok(user), WireId::Real(item)) => offline_progress::record(
                &self.session.state,
                &user,
                offline_progress::Record {
                    item,
                    position_ms,
                    finished,
                    at_ms,
                    record_id,
                },
            )
            .await
            .map_err(|e| match e {
                RecordError::Book => Denial::Invalid { field: "id" },
                RecordError::Item(e) => item_denial(item, &e, "record_progress"),
            }),
            // A series, season or album has no place of its own.
            (Ok(_), synth @ WireId::Synth(_)) => {
                tracing::info!(item.id = %synth, record_id, verdict = "refused", reason = "folder", "offline progress refused, nothing stored");
                metrics::counter!("pharos_offline_progress_total", "outcome" => Verdict::Refused.label())
                    .increment(1);
                Err(Denial::NotFound { what: "item" })
            }
        };
        let out = results.get().init_result();
        match recorded {
            Ok((verdict, data)) => {
                let mut ok = out.init_recorded();
                ok.set_verdict(wire_verdict(verdict));
                write_user_state(ok.init_state(), data);
            }
            Err(denial) => denial.write(out.init_error()),
        }
        Ok(())
    }

    async fn annotations(
        self: Rc<Self>,
        params: wire::AnnotationsParams,
        results: &mut wire::AnnotationsResults,
    ) -> Result<(), capnp::Error> {
        let id = read_item_id(params.get()?.get_id()?)?;
        let listed = match (self.session.current_user().await, id) {
            (Err(denial), _) => Err(denial),
            (Ok(user), WireId::Real(id)) => {
                annotations::list(Surface::Rpc, &self.session.state, &user, id)
                    .await
                    .map_err(|e| annotation_denial(Some(id), &e, "annotations"))
            }
            (Ok(user), synth @ WireId::Synth(_)) => Err(annotation_denial(
                None,
                &annotations::refuse_group(
                    Surface::Rpc,
                    &user,
                    &synth.to_string(),
                    None,
                    Action::List,
                ),
                "annotations",
            )),
        };
        let out = results.get().init_result();
        match listed {
            Ok(found) => {
                let len = u32::try_from(found.len())
                    .map_err(|_| capnp::Error::failed("too many annotations".into()))?;
                let mut list = out.init_annotations(len);
                for (i, a) in (0..len).zip(found.iter()) {
                    write_annotation(list.reborrow().get(i), a);
                }
            }
            Err(denial) => denial.write(out.init_error()),
        }
        Ok(())
    }

    async fn add_annotation(
        self: Rc<Self>,
        params: wire::AddAnnotationParams,
        results: &mut wire::AddAnnotationResults,
    ) -> Result<(), capnp::Error> {
        let params = params.get()?;
        let id = read_item_id(params.get_id()?)?;
        let draft = read_draft(params.get_annotation()?)?;
        let kind = draft.kind;
        let added = match (self.session.current_user().await, id) {
            (Err(denial), _) => Err(denial),
            (Ok(user), WireId::Real(id)) => {
                annotations::add(Surface::Rpc, &self.session.state, &user, id, draft)
                    .await
                    .map_err(|e| annotation_denial(Some(id), &e, "add_annotation"))
            }
            (Ok(user), synth @ WireId::Synth(_)) => Err(annotation_denial(
                None,
                &annotations::refuse_group(
                    Surface::Rpc,
                    &user,
                    &synth.to_string(),
                    Some(kind),
                    Action::Add,
                ),
                "add_annotation",
            )),
        };
        write_one(results.get().init_result(), added);
        Ok(())
    }

    async fn edit_annotation(
        self: Rc<Self>,
        params: wire::EditAnnotationParams,
        results: &mut wire::EditAnnotationResults,
    ) -> Result<(), capnp::Error> {
        let params = params.get()?;
        let annotation_id = params.get_annotation_id();
        let note = params.get_note()?.to_str()?;
        let edited = match self.session.current_user().await {
            Err(denial) => Err(denial),
            Ok(user) => annotations::edit_note(
                Surface::Rpc,
                &self.session.state,
                &user,
                annotation_id,
                None,
                note,
                None,
            )
            .await
            .map_err(|e| annotation_denial(None, &e, "edit_annotation")),
        };
        write_one(results.get().init_result(), edited);
        Ok(())
    }

    async fn remove_annotation(
        self: Rc<Self>,
        params: wire::RemoveAnnotationParams,
        results: &mut wire::RemoveAnnotationResults,
    ) -> Result<(), capnp::Error> {
        let annotation_id = params.get()?.get_annotation_id();
        let removed = match self.session.current_user().await {
            Err(denial) => Err(denial),
            Ok(user) => annotations::remove(
                Surface::Rpc,
                &self.session.state,
                &user,
                annotation_id,
                None,
            )
            .await
            .map(|_| ())
            .map_err(|e| annotation_denial(None, &e, "remove_annotation")),
        };
        let mut out = results.get().init_result();
        match removed {
            Ok(()) => out.set_ok(()),
            Err(denial) => denial.write(out.init_error()),
        }
        Ok(())
    }
}

/// The wire error for an annotation call that answered nothing. The cause and
/// its value are already in the service's `annotation:` line.
fn annotation_denial(item: Option<u64>, e: &AnnotationError, call: &'static str) -> Denial {
    match e {
        AnnotationError::Item(e) => match item {
            Some(id) => item_denial(id, e, call),
            // An edit or remove names no item, but a store that could not
            // say whether the annotation's item is still the caller's is
            // unavailable, as for a named item (and as REST answers 503),
            // never notFound: the mark may well be there.
            None => match e {
                DetailError::Hidden(crate::services::access::ItemHidden::Unavailable(_))
                | DetailError::Store(_) => Denial::Unavailable {
                    dependency: "media store",
                },
                _ => Denial::NotFound { what: "item" },
            },
        },
        AnnotationError::NotFound { .. } | AnnotationError::NotOnItem { .. } => {
            Denial::NotFound { what: "annotation" }
        }
        AnnotationError::Invalid { field, .. } => Denial::Invalid { field },
        AnnotationError::TooLarge { name, value, max } => Denial::Limit {
            name,
            value: *value,
            max: *max,
        },
        AnnotationError::Full { held } => Denial::Limit {
            name: "annotations_per_item",
            value: *held,
            max: u64::from(annotations::MAX_PER_ITEM),
        },
        AnnotationError::Store(_) => Denial::Unavailable {
            dependency: "media store",
        },
        // Capnp sends no precondition, so this is never answered there.
        AnnotationError::Changed { .. } => Denial::Invalid { field: "note" },
    }
}

fn kind_from_wire(kind: WireKind) -> AnnotationKind {
    match kind {
        WireKind::Bookmark => AnnotationKind::Bookmark,
        WireKind::Highlight => AnnotationKind::Highlight,
        WireKind::Note => AnnotationKind::Note,
    }
}

fn kind_to_wire(kind: AnnotationKind) -> WireKind {
    match kind {
        AnnotationKind::Bookmark => WireKind::Bookmark,
        AnnotationKind::Highlight => WireKind::Highlight,
        AnnotationKind::Note => WireKind::Note,
    }
}

fn read_draft(new: new_annotation::Reader<'_>) -> Result<Draft, capnp::Error> {
    let text =
        |t: capnp::text::Reader<'_>| -> Result<String, capnp::Error> { Ok(t.to_str()?.to_owned()) };
    let place = match new.get_place().which()? {
        new_annotation::place::Locator(l) => Place::Locator(text(l?)?),
        new_annotation::place::PositionMs(ms) => Place::Time(ms),
    };
    Ok(Draft {
        kind: kind_from_wire(new.get_kind()?),
        place,
        end_locator: text(new.get_end_locator()?)?,
        quote: text(new.get_quote()?)?,
        note: text(new.get_note()?)?,
    })
}

fn write_annotation(mut out: wire_annotation::Builder<'_>, a: &Annotation) {
    out.set_id(a.id);
    set_item_id(out.reborrow().init_item(), WireId::Real(a.item));
    out.set_kind(kind_to_wire(a.kind));
    match a.position_ms {
        Some(ms) => out.reborrow().init_place().set_position_ms(ms),
        None => out.reborrow().init_place().set_locator(a.locator.as_str()),
    }
    out.set_end_locator(a.end_locator.as_deref().unwrap_or_default());
    out.set_quote(a.quote.as_deref().unwrap_or_default());
    out.set_note(a.note.as_deref().unwrap_or_default());
    out.set_created_at_ms(a.created_at_ms);
    out.set_updated_at_ms(a.updated_at_ms);
}

fn write_one(
    out: pharos_api::pharos_capnp::annotation_result::Builder<'_>,
    answered: Result<Annotation, Denial>,
) {
    match answered {
        Ok(a) => write_annotation(out.init_annotation(), &a),
        Err(denial) => denial.write(out.init_error()),
    }
}

fn wire_verdict(verdict: Verdict) -> ProgressVerdict {
    use ProgressVerdict as W;
    match verdict {
        Verdict::Kept => W::Kept,
        Verdict::Finished => W::Finished,
        Verdict::Older => W::Older,
        Verdict::Repeat => W::Repeat,
        Verdict::BelowMinimum => W::BelowMinimum,
        // Never answered as a verdict: both are errors on the wire.
        Verdict::Refused | Verdict::StoreError => W::Older,
    }
}

fn write_state(
    mut out: pharos_api::pharos_capnp::user_state::Builder<'_>,
    data: UserItemData,
    position: Option<&ReadPosition>,
) {
    write_user_state(out.reborrow(), data);
    if let Some(position) = position {
        write_read_state(out, position);
    }
}

fn write_result(out: user_state_result::Builder<'_>, written: Result<UserItemData, Denial>) {
    match written {
        Ok(data) => write_user_state(out.init_state(), data),
        Err(denial) => denial.write(out.init_error()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::access::ItemHidden;

    /// An edit or remove names no item: a store that could not check the
    /// annotation's item answers `unavailable`, not `notFound`, as REST's
    /// 503 does; an item the caller may not see stays `notFound`.
    #[test]
    fn an_unchecked_item_is_unavailable_not_not_found() {
        let unavailable = Denial::Unavailable {
            dependency: "media store",
        };
        let errors = || {
            [
                DetailError::Hidden(ItemHidden::Unavailable("pool timed out".into())),
                DetailError::Store(pharos_core::DomainError::Backend("pool timed out".into())),
            ]
        };
        for call in ["editAnnotation", "removeAnnotation"] {
            for e in errors() {
                let e = AnnotationError::Item(e);
                assert_eq!(
                    annotation_denial(None, &e, call),
                    unavailable,
                    "{call}: {e:?}"
                );
            }
        }
        assert_eq!(
            annotation_denial(
                None,
                &AnnotationError::Item(DetailError::Hidden(ItemHidden::LibraryNotAllowed)),
                "removeAnnotation"
            ),
            Denial::NotFound { what: "item" }
        );
    }
}
