//! `Session`: a signed-in user's root capability.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use actix_web::web;
use pharos_api::pharos_capnp::session as wire;
use pharos_api::{server, Connection, Denial};
use pharos_core::{
    AuthError, DomainResult, SecretString, TokenId, TokenScope, TokenStore, User, UserId,
    UserPrefStore,
};

use super::bootstrap::{qc_denial, token_denial};
use super::events::{Events, Subscriptions};
use super::group::Group;
use super::library::Library;
use super::playback::Playback;
use super::playlists::Playlists;
use super::prefs::{Prefs, DIAGNOSTICS_OPT_IN};
use super::socket::MessageBucket;
use super::telemetry::{Telemetry, TELEMETRY_BATCHES_PER_SECOND, TELEMETRY_BATCH_BURST};
use super::user_data::UserData;
use super::ConnectionCtx;
use crate::auth::LoginRefusal;
use crate::services::auth::{
    change_own_password, revoke_token, scoped_user_for_token, user_for_token, ChangePasswordError,
    RevokeCause, TokenRefusal,
};
use crate::services::guest_pass::{guest_caller, GuestCaller};
use crate::state::AppState;

/// How long a session trusts the diagnostics opt-in it last read. A batch
/// then costs no store read, and an opt-out made on another device still
/// stops the next batch within this long (one made on this session at once).
pub(super) const OPT_IN_CACHE_TTL: Duration = Duration::from_secs(5);

pub(super) struct Session {
    pub(super) state: web::Data<AppState>,
    ctx: Rc<ConnectionCtx>,
    conn: Rc<Connection>,
    user: User,
    /// The device token this session was opened with; `logout` revokes it.
    pub(super) token: String,
    /// Paces this session's `Telemetry.submit` batches.
    pub(super) telemetry_bucket: RefCell<MessageBucket>,
    /// Paces this session's `Telemetry.report` calls.
    pub(super) report_bucket: RefCell<MessageBucket>,
    /// Paces this session's `listReports`, `getReport` and `deleteReport`.
    pub(super) report_read_bucket: RefCell<MessageBucket>,
    /// The user's `diagnostics.opt_in` and when it was read.
    opt_in_cache: RefCell<Option<(Instant, bool)>>,
    /// Set when the session was resumed with a guest token (ADR-0173): it
    /// is served by [`GuestSession`], and reaches only its own group.
    guest: Option<GuestCaller>,
}

impl Session {
    /// Runs `hook` when this session's connection closes.
    pub(super) fn on_connection_close(&self, hook: impl FnOnce() + 'static) {
        self.ctx.on_close(hook);
    }

    pub(super) fn new(
        state: web::Data<AppState>,
        ctx: Rc<ConnectionCtx>,
        conn: Rc<Connection>,
        user: User,
        token: String,
        guest: Option<GuestCaller>,
    ) -> Self {
        Self {
            state,
            ctx,
            conn,
            user,
            token,
            guest,
            telemetry_bucket: RefCell::new(MessageBucket::with_rate(
                Instant::now(),
                TELEMETRY_BATCH_BURST,
                TELEMETRY_BATCHES_PER_SECOND,
            )),
            report_bucket: RefCell::new(MessageBucket::with_rate(
                Instant::now(),
                super::report::REPORT_BURST,
                super::report::REPORTS_PER_SECOND,
            )),
            report_read_bucket: RefCell::new(MessageBucket::with_rate(
                Instant::now(),
                super::report::REPORT_READ_BURST,
                super::report::REPORT_READS_PER_SECOND,
            )),
            opt_in_cache: RefCell::new(None),
        }
    }

    /// The guest this session serves, when it was resumed with a guest token.
    pub(super) fn guest(&self) -> Option<&GuestCaller> {
        self.guest.as_ref()
    }

    /// Counts and logs a call a guest session may not make, and answers the
    /// denial it gets: `notPermitted{what "guest"}` (ADR-0173 T4).
    pub(super) fn refuse_guest(&self, call: &'static str) -> Denial {
        let pass = self.guest.as_ref().map(|g| g.pass.to_string());
        metrics::counter!("pharos_token_scope_refused_total", "scope" => "guest").increment(1);
        tracing::warn!(
            scope = "guest",
            call,
            pass_id = pass.as_deref().unwrap_or(""),
            "guest session may not make this call; refusing"
        );
        Denial::NotPermitted { what: "guest" }
    }

    /// The caller as a member of a group, checked now: the session's user,
    /// or for a guest session the minter labelled "<name> (guest)", while
    /// its pass still checks out. What `Group` and `Membership` act as.
    pub(super) async fn member_user(&self) -> Result<User, Denial> {
        let Some(guest) = &self.guest else {
            return self.current_user().await;
        };
        if let Some(denial) = self.ended() {
            return Err(denial);
        }
        let refusal = |refusal: TokenRefusal| {
            if let TokenRefusal::Unavailable(detail) = &refusal {
                tracing::warn!(error = %detail, "native guest session: store unavailable");
            }
            token_denial(&refusal)
        };
        let (user, scope) = scoped_user_for_token(&self.state.stores, &self.token)
            .await
            .map_err(refusal)?;
        if scope.guest_pass() != Some(guest.pass) {
            return Err(token_denial(&TokenRefusal::InvalidToken));
        }
        guest_caller(&self.state, user, guest.pass)
            .await
            .map(|g| g.user)
            .map_err(refusal)
    }

    /// `Some` once `logout` ended this session's token on the connection:
    /// every call (and, as they land, every capability getter's calls)
    /// answers it instead of serving the user.
    pub(super) fn ended(&self) -> Option<Denial> {
        self.ctx.has_ended(&self.token).then_some(Denial::Revoked {
            reason: "logged out",
        })
    }

    /// The user this session was signed in as, whether or not its token is
    /// still live.
    pub(super) fn owner(&self) -> UserId {
        self.user.id
    }

    /// The `Events` subscriptions open on this session's connection.
    pub(super) fn subscriptions(&self) -> &Subscriptions {
        &self.ctx.subscriptions
    }

    pub(super) fn conn(&self) -> Rc<Connection> {
        Rc::clone(&self.conn)
    }

    /// Whether the client reached the server over a non-private address:
    /// `ip_is_remote`, as for a Jellyfin request, on the address the
    /// WebSocket upgrade resolved through `trusted_proxies`.
    pub(super) fn client_is_remote(&self) -> bool {
        crate::api::jellyfin::items::ip_is_remote(&self.ctx.client_ip)
    }

    /// The device this session's token was issued to: the server's own
    /// `pharos-native-…` id from sign-in, never one the client states. It is
    /// the key `/Sessions` lists the device under, as the token's device is
    /// for a `/socket` that sends no `deviceId`. `None`, with a WARN, when the
    /// store errors or no longer knows the token: a session is never listed
    /// under a made-up device, which would supersede every other such one.
    pub(super) async fn device_id(&self) -> Option<pharos_core::ClientDeviceId> {
        match self.state.stores.device_for_token(&self.token).await {
            Ok(Some(device)) => Some(pharos_core::ClientDeviceId::from(device)),
            Ok(None) => {
                tracing::warn!("native session: token has no device");
                None
            }
            Err(e) => {
                tracing::warn!(error = %e, "native session: token device lookup failed");
                None
            }
        }
    }

    /// Whether `user` has opted in to sending diagnostics: the pref reads
    /// `true`. Absent or anything else is off.
    pub(super) async fn diagnostics_opted_in(&self, user: UserId) -> DomainResult<bool> {
        let cached = *self.opt_in_cache.borrow();
        if let Some((read_at, opted_in)) = cached {
            if read_at.elapsed() < OPT_IN_CACHE_TTL {
                return Ok(opted_in);
            }
        }
        let opted_in = self
            .state
            .stores
            .get_user_pref(user, DIAGNOSTICS_OPT_IN)
            .await?
            .is_some_and(|v| v == b"true");
        *self.opt_in_cache.borrow_mut() = Some((Instant::now(), opted_in));
        Ok(opted_in)
    }

    /// Drops the cached opt-in so the next batch reads the store.
    pub(super) fn forget_opt_in(&self) {
        *self.opt_in_cache.borrow_mut() = None;
    }

    /// The session's user as the store has them now, so a policy change or
    /// a disabled account applies to the next call, not the next sign-in.
    pub(super) async fn current_user(&self) -> Result<User, Denial> {
        if let Some(denial) = self.ended() {
            return Err(denial);
        }
        user_for_token(&self.state.stores, &self.token)
            .await
            .map_err(|refusal| {
                if let TokenRefusal::Unavailable(detail) = &refusal {
                    tracing::warn!(error = %detail, "native session: token store unavailable");
                }
                token_denial(&refusal)
            })
    }
}

impl server::session::Handler for Session {
    async fn me(
        self: Rc<Self>,
        _params: wire::MeParams,
        results: &mut wire::MeResults,
    ) -> Result<(), capnp::Error> {
        if let Some(denial) = self.ended() {
            denial.write(results.get().init_result().init_error());
            return Ok(());
        }
        // No avatar rather than no answer: the tag only decorates the menu.
        let avatar_tag = crate::avatar::tag(&self.state.stores, self.user.id).await;
        let mut me = results.get().init_result().init_me();
        me.reborrow().init_id().set_uuid(self.user.id.0.as_bytes());
        me.set_name(self.user.name.as_str());
        me.set_is_admin(self.user.policy.admin);
        me.set_avatar_tag(avatar_tag.as_deref().unwrap_or_default());
        Ok(())
    }

    /// Never refused: a getter answers at once so calls can pipeline on it;
    /// each `Library` call checks the session itself.
    async fn library(
        self: Rc<Self>,
        _params: wire::LibraryParams,
        results: &mut wire::LibraryResults,
    ) -> Result<(), capnp::Error> {
        let conn = Rc::clone(&self.conn);
        results
            .get()
            .set_library(server::library::client(Library::new(self), &conn));
        Ok(())
    }

    /// Never refused, like `library`; each `UserData` call checks the
    /// session itself.
    async fn user_data(
        self: Rc<Self>,
        _params: wire::UserDataParams,
        results: &mut wire::UserDataResults,
    ) -> Result<(), capnp::Error> {
        let conn = Rc::clone(&self.conn);
        results
            .get()
            .set_user_data(server::user_data::client(UserData::new(self), &conn));
        Ok(())
    }

    /// Never refused, like `library`; each call checks the session itself.
    async fn playlists(
        self: Rc<Self>,
        _params: wire::PlaylistsParams,
        results: &mut wire::PlaylistsResults,
    ) -> Result<(), capnp::Error> {
        let conn = Rc::clone(&self.conn);
        results
            .get()
            .set_playlists(server::playlists::client(Playlists::new(self), &conn));
        Ok(())
    }

    /// Never refused, like `library`; each `submit` checks the session itself.
    async fn telemetry(
        self: Rc<Self>,
        _params: wire::TelemetryParams,
        results: &mut wire::TelemetryResults,
    ) -> Result<(), capnp::Error> {
        let conn = Rc::clone(&self.conn);
        results
            .get()
            .set_telemetry(server::telemetry::client(Telemetry::new(self), &conn));
        Ok(())
    }

    /// Never refused, like `library`; each `Prefs` call checks the
    /// session itself.
    async fn prefs(
        self: Rc<Self>,
        _params: wire::PrefsParams,
        results: &mut wire::PrefsResults,
    ) -> Result<(), capnp::Error> {
        let conn = Rc::clone(&self.conn);
        results
            .get()
            .set_prefs(server::prefs::client(Prefs::new(self), &conn));
        Ok(())
    }

    /// Never refused, like `library`; each `Playback` call checks the
    /// session itself.
    async fn playback(
        self: Rc<Self>,
        _params: wire::PlaybackParams,
        results: &mut wire::PlaybackResults,
    ) -> Result<(), capnp::Error> {
        let conn = Rc::clone(&self.conn);
        results
            .get()
            .set_playback(server::playback::client(Playback::new(self), &conn));
        Ok(())
    }

    /// Never refused, like `library`; `subscribe` checks the session itself.
    async fn events(
        self: Rc<Self>,
        _params: wire::EventsParams,
        results: &mut wire::EventsResults,
    ) -> Result<(), capnp::Error> {
        let conn = Rc::clone(&self.conn);
        results
            .get()
            .set_events(server::events::client(Events::new(self), &conn));
        Ok(())
    }

    /// Never refused, like `library`; each `Group` call checks the session
    /// itself.
    async fn group(
        self: Rc<Self>,
        _params: wire::GroupParams,
        results: &mut wire::GroupResults,
    ) -> Result<(), capnp::Error> {
        let conn = Rc::clone(&self.conn);
        results
            .get()
            .set_group(server::group::client(Group::new(self), &conn));
        Ok(())
    }

    /// Revokes this session's device token and announces the user, so every
    /// connection signed in with it closes (T025). The user's other devices
    /// stay signed in. A token already gone is a successful logout. This
    /// connection stays open, so the reply arrives and the client can sign
    /// in again on it; its sessions with the token fail `revoked`.
    async fn logout(
        self: Rc<Self>,
        _params: wire::LogoutParams,
        results: &mut wire::LogoutResults,
    ) -> Result<(), capnp::Error> {
        let revoked =
            revoke_token(&self.state, self.user.id, &self.token, RevokeCause::Logout).await;
        let mut done = results.get().init_result();
        match revoked {
            Ok(()) | Err(AuthError::InvalidToken) => {
                self.ctx.end_token(&self.token);
                tracing::info!(user = %self.user.name, "native logout");
                done.set_ok(());
            }
            Err(e) => {
                tracing::warn!(user = %self.user.name, error = %e, "native logout: revoke failed");
                Denial::Unavailable {
                    dependency: "token store",
                }
                .write(done.init_error());
            }
        }
        Ok(())
    }

    /// A narrow token for image loaders and media players that cannot send
    /// the device token or a cookie (B542, V437, ADR-0058). It reaches only
    /// GET and HEAD on item images and on everything under `/videos/{id}/`
    /// and `/audio/{id}/` (streams, playlists, subtitles, trickplay,
    /// attachments, lyrics), expires after
    /// `[server.native_api].media_token_ttl_secs`, and is bound to the
    /// device `pharos-native:media`. A revoked or ended session is refused
    /// like any other call, and revoking the session's token (sign-out, device
    /// or session revoke) removes the media token with it.
    async fn media_token(
        self: Rc<Self>,
        _params: wire::MediaTokenParams,
        results: &mut wire::MediaTokenResults,
    ) -> Result<(), capnp::Error> {
        let user = match self.current_user().await {
            Ok(user) => user,
            Err(denial) => {
                let outcome = match denial {
                    Denial::Unavailable { .. } => MediaTokenOutcome::StoreUnavailable,
                    _ => MediaTokenOutcome::Rejected,
                };
                outcome.count();
                tracing::info!(
                    outcome = outcome.label(),
                    denial = ?denial,
                    "native media token refused"
                );
                denial.write(results.get().init_result().init_error());
                return Ok(());
            }
        };
        let ttl_secs = self.ctx.media_token_ttl_secs();
        // Issued as a child of this session's own token, so ending the session
        // by any path ends the media token with it (B543, V438).
        let parent = TokenId(self.state.stores.token_id(&self.token));
        let issued = self
            .state
            .stores
            .issue_child_with_ttl(
                user.id,
                MEDIA_TOKEN_DEVICE_ID,
                i64::from(ttl_secs),
                TokenScope::Media,
                &parent,
            )
            .await;
        let result = results.get().init_result();
        match issued {
            Ok(issued) => {
                MediaTokenOutcome::Ok.count();
                let secret = issued.secret.0.expose();
                // The id prefix names the token in the log; the secret
                // never reaches it.
                tracing::info!(
                    user = %user.name,
                    token_id = %issued.id.0.chars().take(8).collect::<String>(),
                    ttl_secs,
                    "native media token issued"
                );
                let mut out = result.init_token();
                out.set_token(secret);
                // The store's own expiry: cut to the session token's when that ends sooner.
                out.set_expires_at_ms(
                    u64::try_from(issued.expires_at)
                        .unwrap_or(0)
                        .saturating_mul(1000),
                );
            }
            Err(e) => {
                let outcome = match e {
                    AuthError::Backend(_) => MediaTokenOutcome::StoreUnavailable,
                    _ => MediaTokenOutcome::Rejected,
                };
                outcome.count();
                tracing::warn!(
                    user = %user.name,
                    outcome = outcome.label(),
                    error = %e,
                    "native media token refused"
                );
                // An `InvalidToken` here is the session's own token, revoked
                // or expired since `current_user()`: answer it as revoked so
                // the client signs in again instead of retrying a store fault.
                match e {
                    AuthError::InvalidToken => Denial::Revoked {
                        reason: "session ended",
                    },
                    _ => Denial::Unavailable {
                        dependency: "token store",
                    },
                }
                .write(result.init_error());
            }
        }
        Ok(())
    }

    /// A short-lived Full token for the web UI's Manage pages (B920, V880,
    /// ADR-0082), which drive the admin endpoints of the Jellyfin API with a
    /// header: the browser's session cookie is `HttpOnly`, and no cookie
    /// authorizes a write (V191). Admins only. Issued as a child of this
    /// session's token, so ending the session by any path ends it, and it
    /// lives [`MANAGE_TOKEN_TTL_SECS`] at most.
    async fn manage_token(
        self: Rc<Self>,
        _params: wire::ManageTokenParams,
        results: &mut wire::ManageTokenResults,
    ) -> Result<(), capnp::Error> {
        let user = match self.current_user().await {
            Ok(user) => user,
            Err(denial) => {
                let outcome = match denial {
                    Denial::Unavailable { .. } => ManageTokenOutcome::StoreUnavailable,
                    _ => ManageTokenOutcome::Rejected,
                };
                outcome.count();
                tracing::info!(
                    outcome = outcome.label(),
                    denial = ?denial,
                    "native manage token refused"
                );
                denial.write(results.get().init_result().init_error());
                return Ok(());
            }
        };
        if !user.policy.admin {
            ManageTokenOutcome::NotAdmin.count();
            tracing::info!(
                user = %user.name,
                outcome = ManageTokenOutcome::NotAdmin.label(),
                "native manage token refused"
            );
            Denial::NotPermitted {
                what: "manage is for admins",
            }
            .write(results.get().init_result().init_error());
            return Ok(());
        }
        let parent = TokenId(self.state.stores.token_id(&self.token));
        let issued = self
            .state
            .stores
            .issue_child_with_ttl(
                user.id,
                MANAGE_TOKEN_DEVICE_ID,
                MANAGE_TOKEN_TTL_SECS,
                TokenScope::Full,
                &parent,
            )
            .await;
        let result = results.get().init_result();
        match issued {
            Ok(issued) => {
                ManageTokenOutcome::Ok.count();
                tracing::info!(
                    user = %user.name,
                    outcome = ManageTokenOutcome::Ok.label(),
                    token_id = %issued.id.0.chars().take(8).collect::<String>(),
                    ttl_secs = MANAGE_TOKEN_TTL_SECS,
                    "native manage token issued"
                );
                let mut out = result.init_token();
                out.set_token(issued.secret.0.expose());
                out.set_expires_at_ms(
                    u64::try_from(issued.expires_at)
                        .unwrap_or(0)
                        .saturating_mul(1000),
                );
            }
            Err(e) => {
                let outcome = match e {
                    AuthError::Backend(_) => ManageTokenOutcome::StoreUnavailable,
                    _ => ManageTokenOutcome::Rejected,
                };
                outcome.count();
                tracing::warn!(
                    user = %user.name,
                    outcome = outcome.label(),
                    error = %e,
                    "native manage token refused"
                );
                match e {
                    AuthError::InvalidToken => Denial::Revoked {
                        reason: "session ended",
                    },
                    _ => Denial::Unavailable {
                        dependency: "token store",
                    },
                }
                .write(result.init_error());
            }
        }
        Ok(())
    }

    /// The user's own password (V361): see [`change_own_password`]. This
    /// session's token is kept, so the caller stays signed in here; the
    /// user's other sessions close.
    async fn change_password(
        self: Rc<Self>,
        params: wire::ChangePasswordParams,
        results: &mut wire::ChangePasswordResults,
    ) -> Result<(), capnp::Error> {
        let user = match self.current_user().await {
            Ok(user) => user,
            Err(denial) => {
                denial.write(results.get().init_result().init_error());
                return Ok(());
            }
        };
        let params = params.get()?;
        // Not UTF-8: it cannot be the current password, nor one to store.
        let (Ok(current), Ok(new)) = (
            params.get_current()?.to_string(),
            params.get_new()?.to_string(),
        ) else {
            Denial::NotPermitted {
                what: "current password is wrong",
            }
            .write(results.get().init_result().init_error());
            return Ok(());
        };
        let changed = change_own_password(
            &self.state,
            &user,
            &SecretString::new(current),
            &SecretString::new(new),
            self.ctx.client_ip,
            &self.token,
        )
        .await;
        let mut done = results.get().init_result();
        match changed {
            Ok(_) => done.set_ok(()),
            Err(e) => write_change_password_error(&e, done.init_error()),
        }
        Ok(())
    }

    /// Approves a Quick Connect code shown on another device (V428), which
    /// then signs in as this user; an unknown or expired code answers notFound.
    async fn quick_connect_authorize(
        self: Rc<Self>,
        params: wire::QuickConnectAuthorizeParams,
        results: &mut wire::QuickConnectAuthorizeResults,
    ) -> Result<(), capnp::Error> {
        let user = match self.current_user().await {
            Ok(user) => user,
            Err(denial) => {
                denial.write(results.get().init_result().init_error());
                return Ok(());
            }
        };
        let code = match params.get()?.get_code().ok().and_then(|r| r.to_str().ok()) {
            Some(s) if !s.trim().is_empty() => s.trim().to_string(),
            _ => {
                let done = results.get().init_result();
                let mut error = done.init_error();
                error.set_reason("a quick connect code is required");
                let mut invalid = error.get_kind().init_invalid();
                invalid.set_field("code");
                invalid.set_value("");
                return Ok(());
            }
        };
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let sent = self
            .state
            .quick_connect
            .tx
            .send(crate::quick_connect::QcMsg::Authorize {
                code,
                by: user.id,
                reply: reply_tx,
            })
            .await;
        if sent.is_err() {
            Denial::Unavailable {
                dependency: "quick connect",
            }
            .write(results.get().init_result().init_error());
            return Ok(());
        }
        let res = match reply_rx.await {
            Ok(res) => res,
            Err(_) => {
                Denial::Unavailable {
                    dependency: "quick connect",
                }
                .write(results.get().init_result().init_error());
                return Ok(());
            }
        };
        let mut done = results.get().init_result();
        match res {
            Ok(true) => done.set_ok(()),
            Ok(false) => Denial::NotFound {
                what: "quick connect code",
            }
            .write(done.init_error()),
            Err(refusal) => qc_denial(refusal).write(done.init_error()),
        }
        Ok(())
    }

    /// The session user's own avatar (V362): checked and re-encoded by
    /// [`crate::avatar::set`]; answers the new tag.
    async fn set_avatar(
        self: Rc<Self>,
        params: wire::SetAvatarParams,
        results: &mut wire::SetAvatarResults,
    ) -> Result<(), capnp::Error> {
        let user = match self.current_user().await {
            Ok(user) => user,
            Err(denial) => {
                denial.write(results.get().init_result().init_error());
                return Ok(());
            }
        };
        let image = params.get()?.get_image()?;
        let mut result = results.get().init_result();
        if image.len() > NATIVE_MAX_AVATAR_BYTES {
            let mut error = result.init_error();
            error.set_reason("the picture is too large");
            let mut limit = error.get_kind().init_limit();
            limit.set_name("avatar_bytes");
            limit.set_value(image.len() as u64);
            limit.set_max(NATIVE_MAX_AVATAR_BYTES as u64);
            return Ok(());
        }
        match crate::avatar::set(
            &self.state.stores,
            user.id,
            image.to_vec(),
            crate::avatar::raw,
        )
        .await
        {
            Ok(tag) => result.set_tag(tag.as_str()),
            Err(e) => write_avatar_error(&e, result.init_error()),
        }
        Ok(())
    }

    async fn remove_avatar(
        self: Rc<Self>,
        _params: wire::RemoveAvatarParams,
        results: &mut wire::RemoveAvatarResults,
    ) -> Result<(), capnp::Error> {
        let user = match self.current_user().await {
            Ok(user) => user,
            Err(denial) => {
                denial.write(results.get().init_result().init_error());
                return Ok(());
            }
        };
        let mut done = results.get().init_result();
        match crate::avatar::remove(&self.state.stores, user.id).await {
            Ok(_) => done.set_ok(()),
            Err(e) => {
                tracing::warn!(user = %user.name, error = %e, "native avatar remove failed");
                Denial::Unavailable {
                    dependency: "user store",
                }
                .write(done.init_error());
            }
        }
        Ok(())
    }

    async fn my_devices(
        self: Rc<Self>,
        _params: wire::MyDevicesParams,
        results: &mut wire::MyDevicesResults,
    ) -> Result<(), capnp::Error> {
        let user = match self.current_user().await {
            Ok(user) => user,
            Err(denial) => {
                denial.write(results.get().init_result().init_error());
                return Ok(());
            }
        };
        let devices = match crate::services::devices::devices_of(&self.state, user.id).await {
            Ok(devices) => devices,
            Err(e) => {
                tracing::warn!(user = %user.name, error = %e, "native device list failed");
                Denial::Unavailable {
                    dependency: "token store",
                }
                .write(results.get().init_result().init_error());
                return Ok(());
            }
        };
        let current = {
            use pharos_core::TokenStore as _;
            self.state
                .stores
                .device_for_token(&self.token)
                .await
                .ok()
                .flatten()
        };
        let len = u32::try_from(devices.len()).unwrap_or(u32::MAX);
        let mut list = results.get().init_result().init_devices(len);
        for (i, d) in devices.iter().enumerate().take(len as usize) {
            let mut b = list.reborrow().get(i as u32);
            b.set_id(d.id.as_str());
            b.set_name(d.name.as_str());
            b.set_current(current.as_deref() == Some(d.id.as_str()));
            b.set_app(d.app.as_str());
            b.set_last_used_at_ms(d.last_used_unix_secs.saturating_mul(1000));
            let codecs_len = u32::try_from(d.denied_audio_codecs.len()).unwrap_or(u32::MAX);
            let mut codecs = b.init_converted_audio(codecs_len);
            for (j, c) in d
                .denied_audio_codecs
                .iter()
                .enumerate()
                .take(codecs_len as usize)
            {
                codecs.set(j as u32, c.as_str());
            }
        }
        Ok(())
    }

    async fn set_device_converted_audio(
        self: Rc<Self>,
        params: wire::SetDeviceConvertedAudioParams,
        results: &mut wire::SetDeviceConvertedAudioResults,
    ) -> Result<(), capnp::Error> {
        use crate::services::devices::SetConvertedAudioError;
        let user = match self.current_user().await {
            Ok(user) => user,
            Err(denial) => {
                denial.write(results.get().init_result().init_error());
                return Ok(());
            }
        };
        let params = params.get()?;
        let device_id = params
            .get_device_id()
            .ok()
            .and_then(|r| r.to_str().ok())
            .unwrap_or_default()
            .to_string();
        // Compared as stored: `myDevices` answers ids untrimmed.
        if device_id.trim().is_empty() {
            Denial::Invalid { field: "deviceId" }.write(results.get().init_result().init_error());
            return Ok(());
        }
        let mut codecs = Vec::new();
        if let Ok(list) = params.get_codecs() {
            for c in list.iter() {
                match c.ok().and_then(|r| r.to_str().ok()) {
                    Some(c) => codecs.push(c.to_string()),
                    None => {
                        Denial::Invalid { field: "codecs" }
                            .write(results.get().init_result().init_error());
                        return Ok(());
                    }
                }
            }
        }
        let mut done = results.get().init_result();
        match crate::services::devices::set_own_converted_audio(
            &self.state,
            user.id,
            &user.name,
            &device_id,
            &codecs,
        )
        .await
        {
            Ok(_) => done.set_ok(()),
            Err(SetConvertedAudioError::NotSignedIn(_)) => Denial::NotPermitted {
                what: "a device this user is not signed in on",
            }
            .write(done.init_error()),
            Err(SetConvertedAudioError::Refused(_)) => {
                Denial::Invalid { field: "codecs" }.write(done.init_error());
            }
            Err(SetConvertedAudioError::Store(e)) => {
                tracing::warn!(user = %user.name, device.id = %device_id, error = %e, "native device sound formats write failed");
                Denial::Unavailable {
                    dependency: "config store",
                }
                .write(done.init_error());
            }
        }
        Ok(())
    }

    async fn reader_passwords(
        self: Rc<Self>,
        _params: wire::ReaderPasswordsParams,
        results: &mut wire::ReaderPasswordsResults,
    ) -> Result<(), capnp::Error> {
        let user = match self.current_user().await {
            Ok(user) => user,
            Err(denial) => {
                denial.write(results.get().init_result().init_error());
                return Ok(());
            }
        };
        let listed = match crate::services::reader_password::list(&self.state, &user).await {
            Ok(listed) => listed,
            Err(e) => {
                tracing::warn!(user = %user.name, error = %e, "native reader password list failed");
                Denial::Unavailable {
                    dependency: "reader password store",
                }
                .write(results.get().init_result().init_error());
                return Ok(());
            }
        };
        let len = u32::try_from(listed.len()).unwrap_or(u32::MAX);
        let mut list = results.get().init_result().init_passwords(len);
        for (i, p) in listed.iter().enumerate().take(len as usize) {
            write_reader_password(list.reborrow().get(i as u32), p);
        }
        Ok(())
    }

    async fn create_reader_password(
        self: Rc<Self>,
        params: wire::CreateReaderPasswordParams,
        results: &mut wire::CreateReaderPasswordResults,
    ) -> Result<(), capnp::Error> {
        use crate::services::reader_password::{CreateError, MAX_LIVE_PER_USER};
        let user = match self.current_user().await {
            Ok(user) => user,
            Err(denial) => {
                denial.write(results.get().init_result().init_error());
                return Ok(());
            }
        };
        let Some(label) = params
            .get()?
            .get_label()
            .ok()
            .and_then(|r| r.to_str().ok())
            .map(str::to_owned)
        else {
            Denial::Invalid { field: "label" }.write(results.get().init_result().init_error());
            return Ok(());
        };
        let created =
            match crate::services::reader_password::create(&self.state, &user, &label).await {
                Ok(created) => created,
                Err(e) => {
                    let denial = match &e {
                        CreateError::Label(_) => Denial::Invalid { field: "label" },
                        CreateError::Limit { held } => Denial::Limit {
                            name: "readerPasswords",
                            value: u64::try_from(*held).unwrap_or(u64::MAX),
                            max: u64::try_from(MAX_LIVE_PER_USER).unwrap_or(u64::MAX),
                        },
                        CreateError::Store(_) => Denial::Unavailable {
                            dependency: "reader password store",
                        },
                        CreateError::Rng(_) | CreateError::Hash(_) | CreateError::NoFreeId => {
                            Denial::Unavailable {
                                dependency: "password hasher",
                            }
                        }
                    };
                    denial.write(results.get().init_result().init_error());
                    return Ok(());
                }
            };
        let mut out = results.get().init_result().init_created();
        write_reader_password(out.reborrow().init_listed(), &created.listed);
        out.set_password(created.password.expose());
        out.set_opds_path(format!("{}/", crate::api::opds::PREFIX).as_str());
        Ok(())
    }

    async fn revoke_reader_password(
        self: Rc<Self>,
        params: wire::RevokeReaderPasswordParams,
        results: &mut wire::RevokeReaderPasswordResults,
    ) -> Result<(), capnp::Error> {
        let user = match self.current_user().await {
            Ok(user) => user,
            Err(denial) => {
                denial.write(results.get().init_result().init_error());
                return Ok(());
            }
        };
        let id = params
            .get()?
            .get_id()
            .ok()
            .and_then(|r| r.to_str().ok())
            .and_then(pharos_core::ReaderPasswordId::parse);
        let mut done = results.get().init_result();
        // An id that cannot be one is held by nobody: the same answer as an
        // unknown one, so the call reveals nothing about the alphabet.
        let Some(id) = id else {
            Denial::NotFound {
                what: "reader password",
            }
            .write(done.init_error());
            return Ok(());
        };
        match crate::services::reader_password::revoke(&self.state, &user, &id).await {
            Ok(true) => done.set_ok(()),
            Ok(false) => Denial::NotFound {
                what: "reader password",
            }
            .write(done.init_error()),
            Err(_) => Denial::Unavailable {
                dependency: "reader password store",
            }
            .write(done.init_error()),
        }
        Ok(())
    }

    /// Signs the user out of another of their devices (051 FR-802).
    async fn sign_out_device(
        self: Rc<Self>,
        params: wire::SignOutDeviceParams,
        results: &mut wire::SignOutDeviceResults,
    ) -> Result<(), capnp::Error> {
        use crate::services::devices::SignOutError;
        let user = match self.current_user().await {
            Ok(user) => user,
            Err(denial) => {
                denial.write(results.get().init_result().init_error());
                return Ok(());
            }
        };
        let device_id = params
            .get()?
            .get_device_id()
            .ok()
            .and_then(|r| r.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let mut done = results.get().init_result();
        if device_id.trim().is_empty() {
            Denial::Invalid { field: "deviceId" }.write(done.init_error());
            return Ok(());
        }
        match crate::services::devices::sign_out_device(
            &self.state,
            user.id,
            &user.name,
            &self.token,
            &device_id,
        )
        .await
        {
            Ok(()) => done.set_ok(()),
            Err(SignOutError::NotFound(_)) => {
                Denial::NotFound { what: "device" }.write(done.init_error())
            }
            Err(SignOutError::ThisDevice(_)) => Denial::NotPermitted {
                what: "signing out this device here; use logout",
            }
            .write(done.init_error()),
            Err(SignOutError::Store(e)) => {
                tracing::warn!(user = %user.name, device.id = %device_id, error = %e, "native device sign-out failed");
                Denial::Unavailable {
                    dependency: "token store",
                }
                .write(done.init_error());
            }
        }
        Ok(())
    }

    /// Signs the user out of every device but this one (051 FR-802).
    async fn sign_out_other_devices(
        self: Rc<Self>,
        _params: wire::SignOutOtherDevicesParams,
        results: &mut wire::SignOutOtherDevicesResults,
    ) -> Result<(), capnp::Error> {
        let user = match self.current_user().await {
            Ok(user) => user,
            Err(denial) => {
                denial.write(results.get().init_result().init_error());
                return Ok(());
            }
        };
        let mut result = results.get().init_result();
        match crate::services::devices::sign_out_other_devices(&self.state, user.id, &self.token)
            .await
        {
            Ok(n) => result.set_count(u32::try_from(n).unwrap_or(u32::MAX)),
            Err(e) => {
                tracing::warn!(user = %user.name, error = %e, "native sign-out of other devices failed");
                Denial::Unavailable {
                    dependency: "token store",
                }
                .write(result.init_error());
            }
        }
        Ok(())
    }
}

/// One listed e-reader password on the wire; never the hash or the secret.
fn write_reader_password(
    mut b: pharos_api::pharos_capnp::reader_password::Builder<'_>,
    p: &pharos_core::ReaderPassword,
) {
    b.set_id(p.id.as_str());
    b.set_label(p.label.as_str());
    b.set_created_at_ms(p.created_at.saturating_mul(1000));
    b.set_last_used_at_ms(p.last_used_at.unwrap_or(0).saturating_mul(1000));
}

/// The device id a media token is stored under: the session's own device
/// id is not kept past sign-in, so every native media token shares one.
const MEDIA_TOKEN_DEVICE_ID: &str = "pharos-native:media";

/// `pharos_media_token_issued_total`. A dashboard contract: bounded, stable.
/// What a session resumed with a guest token serves (ADR-0173): `me` (the
/// guest's label, no account), and `group`, whose calls reach only the
/// guest's own group. Every other call is refused `notPermitted{what
/// "guest"}`, counted under `pharos_token_scope_refused_total{scope="guest"}`;
/// a capability getter answers a capability whose every call is refused so.
pub(super) struct GuestSession(pub(super) Rc<Session>);

impl GuestSession {
    fn refused(&self, call: &'static str) -> Rc<server::session::Refused> {
        let denial = self.0.refuse_guest(call);
        Rc::new(server::session::Refused(self.0.conn(), Rc::new(denial)))
    }
}

/// A [`GuestSession`] method that refuses, through the generated `Refused`
/// handler so every result shape is filled with the same denial.
macro_rules! guest_refuses {
    ($($method:ident($params:ident, $results:ident);)*) => {
        $(
            async fn $method(
                self: Rc<Self>,
                params: wire::$params,
                results: &mut wire::$results,
            ) -> Result<(), capnp::Error> {
                server::session::Handler::$method(self.refused(stringify!($method)), params, results)
                    .await
            }
        )*
    };
}

impl server::session::Handler for GuestSession {
    /// The guest as the group knows them: no account id, never an admin.
    async fn me(
        self: Rc<Self>,
        _params: wire::MeParams,
        results: &mut wire::MeResults,
    ) -> Result<(), capnp::Error> {
        match self.0.member_user().await {
            Ok(user) => {
                let mut me = results.get().init_result().init_me();
                me.reborrow()
                    .init_id()
                    .set_uuid(uuid::Uuid::nil().as_bytes());
                me.set_name(user.name.as_str());
                me.set_is_admin(false);
                me.set_avatar_tag("");
            }
            Err(denial) => denial.write(results.get().init_result().init_error()),
        }
        Ok(())
    }

    /// Each `Group` call checks the guest itself: only `join` of its own
    /// group and `clock` are served.
    async fn group(
        self: Rc<Self>,
        _params: wire::GroupParams,
        results: &mut wire::GroupResults,
    ) -> Result<(), capnp::Error> {
        let conn = self.0.conn();
        results
            .get()
            .set_group(server::group::client(Group::new(Rc::clone(&self.0)), &conn));
        Ok(())
    }

    guest_refuses! {
        library(LibraryParams, LibraryResults);
        user_data(UserDataParams, UserDataResults);
        playback(PlaybackParams, PlaybackResults);
        events(EventsParams, EventsResults);
        prefs(PrefsParams, PrefsResults);
        telemetry(TelemetryParams, TelemetryResults);
        admin(AdminParams, AdminResults);
        logout(LogoutParams, LogoutResults);
        change_password(ChangePasswordParams, ChangePasswordResults);
        set_avatar(SetAvatarParams, SetAvatarResults);
        remove_avatar(RemoveAvatarParams, RemoveAvatarResults);
        quick_connect_authorize(QuickConnectAuthorizeParams, QuickConnectAuthorizeResults);
        media_token(MediaTokenParams, MediaTokenResults);
        manage_token(ManageTokenParams, ManageTokenResults);
        my_devices(MyDevicesParams, MyDevicesResults);
        set_device_converted_audio(SetDeviceConvertedAudioParams, SetDeviceConvertedAudioResults);
        reader_passwords(ReaderPasswordsParams, ReaderPasswordsResults);
        create_reader_password(CreateReaderPasswordParams, CreateReaderPasswordResults);
        revoke_reader_password(RevokeReaderPasswordParams, RevokeReaderPasswordResults);
        playlists(PlaylistsParams, PlaylistsResults);
        sign_out_device(SignOutDeviceParams, SignOutDeviceResults);
        sign_out_other_devices(SignOutOtherDevicesParams, SignOutOtherDevicesResults);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MediaTokenOutcome {
    /// A token was issued.
    Ok,
    /// The token store could not answer.
    StoreUnavailable,
    /// The session was revoked or ended, or the store refused to issue.
    Rejected,
}

impl MediaTokenOutcome {
    #[cfg(test)]
    pub(crate) const ALL: [MediaTokenOutcome; 3] =
        [Self::Ok, Self::StoreUnavailable, Self::Rejected];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::StoreUnavailable => "store_unavailable",
            Self::Rejected => "rejected",
        }
    }

    fn count(self) {
        metrics::counter!("pharos_media_token_issued_total", "outcome" => self.label())
            .increment(1);
    }
}

/// The device id every manage token is stored under, like
/// [`MEDIA_TOKEN_DEVICE_ID`].
const MANAGE_TOKEN_DEVICE_ID: &str = "pharos-native:manage";

/// Whether `device_id` names a token issued as a child of a session (a media
/// or manage token) rather than a device: the device list shows the session's
/// own device, not one row per child (B920).
pub fn is_child_token_device(device_id: &str) -> bool {
    matches!(device_id, MEDIA_TOKEN_DEVICE_ID | MANAGE_TOKEN_DEVICE_ID)
}

/// How long a manage token lives: an hour, and the page asks for another
/// before it ends. Short, because script on the page can read it.
pub const MANAGE_TOKEN_TTL_SECS: i64 = 3_600;

/// `pharos_manage_token_issued_total`. A dashboard contract: bounded, stable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ManageTokenOutcome {
    /// A token was issued.
    Ok,
    /// The user is not an admin.
    NotAdmin,
    /// The token store could not answer.
    StoreUnavailable,
    /// The session was revoked or ended, or the store refused to issue.
    Rejected,
}

impl ManageTokenOutcome {
    #[cfg(test)]
    pub(crate) const ALL: [ManageTokenOutcome; 4] = [
        Self::Ok,
        Self::NotAdmin,
        Self::StoreUnavailable,
        Self::Rejected,
    ];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::NotAdmin => "not_admin",
            Self::StoreUnavailable => "store_unavailable",
            Self::Rejected => "rejected",
        }
    }

    fn count(self) {
        metrics::counter!("pharos_manage_token_issued_total", "outcome" => self.label())
            .increment(1);
    }
}

/// Largest picture `setAvatar` takes. A WebSocket message is at most 1 MiB,
/// and the web UI scales a photo down before it sends it.
pub const NATIVE_MAX_AVATAR_BYTES: usize = 768 * 1024;

/// A refused `setAvatar`: a picture the server would not take is `invalid`
/// (field `image`), with the reason fit to show; failures of ours are
/// `unavailable`.
fn write_avatar_error(
    error: &crate::avatar::AvatarError,
    mut out: pharos_api::pharos_capnp::error::Builder<'_>,
) {
    use crate::avatar::AvatarError;
    match error {
        AvatarError::Empty
        | AvatarError::TooLarge { .. }
        | AvatarError::Unsupported
        | AvatarError::Decode(_) => {
            out.set_reason(match error {
                AvatarError::Empty => "the picture is empty",
                AvatarError::TooLarge { .. } => "the picture is too large",
                AvatarError::Unsupported => "not a PNG, JPEG, WebP or GIF picture",
                _ => "the picture could not be read",
            });
            let mut invalid = out.get_kind().init_invalid();
            invalid.set_field("image");
            invalid.set_value("");
        }
        AvatarError::Busy => Denial::Unavailable {
            dependency: "image decoder",
        }
        .write(out),
        AvatarError::Encode(_) | AvatarError::Store(_) => Denial::Unavailable {
            dependency: "user store",
        }
        .write(out),
    }
}

/// A refused `changePassword` as the client sees it; backend error text
/// stays in the log.
fn write_change_password_error(
    error: &ChangePasswordError,
    mut out: pharos_api::pharos_capnp::error::Builder<'_>,
) {
    let denial = match error {
        ChangePasswordError::EmptyNew => {
            out.set_reason("a new password is required");
            let mut invalid = out.get_kind().init_invalid();
            invalid.set_field("new");
            invalid.set_value("");
            return;
        }
        // Stored already: say so, so the client does not retry with the
        // old password. A retry with the new one revokes again.
        ChangePasswordError::Revoke(_) => {
            out.set_reason(pharos_api::PASSWORD_CHANGED_REVOKE_FAILED);
            out.get_kind().set_unavailable("token store");
            return;
        }
        ChangePasswordError::Refused(LoginRefusal::Invalid | LoginRefusal::LockedOut(_)) => {
            Denial::NotPermitted {
                what: "current password is wrong",
            }
        }
        // V174: the wait is machine-readable, in seconds.
        ChangePasswordError::Refused(LoginRefusal::Throttled(retry)) => Denial::Throttled {
            name: "login_retry_after_secs",
            retry_after_secs: retry.secs,
        },
        ChangePasswordError::Refused(LoginRefusal::Backend(_)) | ChangePasswordError::Store(_) => {
            Denial::Unavailable {
                dependency: "user store",
            }
        }
    };
    denial.write(out);
}

#[cfg(test)]
mod tests {
    use super::{ManageTokenOutcome, MediaTokenOutcome};

    /// The outcome labels are a dashboard contract: fixed and distinct.
    #[test]
    fn media_token_outcome_labels_are_stable_and_distinct() {
        let labels: Vec<_> = MediaTokenOutcome::ALL.iter().map(|o| o.label()).collect();
        assert_eq!(labels, ["ok", "store_unavailable", "rejected"]);
    }

    #[test]
    fn manage_token_outcome_labels_are_stable_and_distinct() {
        let labels: Vec<_> = ManageTokenOutcome::ALL.iter().map(|o| o.label()).collect();
        assert_eq!(labels, ["ok", "not_admin", "store_unavailable", "rejected"]);
    }
}
