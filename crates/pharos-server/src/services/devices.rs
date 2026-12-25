//! A user's own devices: which devices they are signed in on, and the
//! sound formats each is sent converted (T130, ADR-0095). Both the Jellyfin
//! `/Devices` endpoints and the native `Session.myDevices` /
//! `Session.setDeviceConvertedAudio` decide here, so an owner may do the same
//! over either API.

use pharos_core::{TokenStore as _, UserId};

use crate::services::playback::{
    denied_audio_codecs_key, normalise_denied_audio_codecs, try_denied_audio_codecs,
    DeniedCodecsError,
};
use crate::state::AppState;

/// A device a user is signed in on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedDevice {
    pub id: String,
    /// The name an admin or the owner gave it, else the app it signed in
    /// from, else its id.
    pub name: String,
    /// The app it signed in from (051 FR-801); empty when it signed in
    /// before Pharos recorded that.
    pub app: String,
    /// When it was last used, else when it signed in, unix seconds.
    pub last_used_unix_secs: i64,
    /// The audio codecs it is sent converted, normalised and sorted.
    pub denied_audio_codecs: Vec<String>,
}

/// Why a device's sound formats could not be set.
#[derive(Debug, thiserror::Error)]
pub enum SetConvertedAudioError {
    /// The caller is not signed in on the device.
    #[error("not signed in on device {0}")]
    NotSignedIn(String),
    #[error(transparent)]
    Refused(#[from] DeniedCodecsError),
    #[error("store unavailable: {0}")]
    Store(String),
}

/// The name an admin or the owner gave `device_id`, if any.
async fn custom_name(state: &AppState, device_id: &str) -> Option<String> {
    use pharos_store_sqlx::ServerConfigStore as _;
    state
        .stores
        .load_named_config(&format!("devname:{device_id}"))
        .await
        .ok()
        .flatten()
        .filter(|s| !s.is_empty())
}

/// The name shown for `device_id`: the stored custom name, else the id.
pub async fn display_name(state: &AppState, device_id: &str) -> String {
    custom_name(state, device_id)
        .await
        .unwrap_or_else(|| device_id.to_string())
}

/// Whether `user` holds a token issued to `device_id`. A media or manage
/// token is a child of a session, not a device of its own, so it never
/// counts.
pub async fn is_signed_in_on(
    state: &AppState,
    user: UserId,
    device_id: &str,
) -> Result<bool, String> {
    if crate::api::pharos::rpc::is_child_token_device(device_id) {
        return Ok(false);
    }
    let tokens = state
        .stores
        .tokens_for(user)
        .await
        .map_err(|e| e.to_string())?;
    Ok(tokens.iter().any(|t| t.device_id == device_id))
}

/// The devices `user` is signed in on, once each, most recently used first
/// (051 FR-801): every device with a live sign-in, never an API key, a cast
/// TV's playback pass or a session's media token.
pub async fn devices_of(state: &AppState, user: UserId) -> Result<Vec<OwnedDevice>, String> {
    let sessions = state
        .stores
        .sessions_for(user)
        .await
        .map_err(|e| e.to_string())?;
    let mut out: Vec<OwnedDevice> = Vec::with_capacity(sessions.len());
    // `sessions_for` lists only parentless full-scope tokens, so a media or
    // manage token never shows; a full session under a reserved child id
    // (refused at sign-in since 051) still shows, so it can be signed out.
    for s in sessions {
        let app = s.client.unwrap_or_default();
        let name = match custom_name(state, &s.device_id).await {
            Some(name) => name,
            None if !app.is_empty() => app.clone(),
            None => s.device_id.clone(),
        };
        out.push(OwnedDevice {
            name,
            app,
            last_used_unix_secs: s.last_used_unix_secs.unwrap_or(s.signed_in_at_unix_secs),
            denied_audio_codecs: try_denied_audio_codecs(state, &s.device_id)
                .await
                .map_err(|e| format!("sound formats of device {}: {e}", s.device_id))?,
            id: s.device_id,
        });
    }
    Ok(out)
}

/// Why a device could not be signed out (051 FR-802).
#[derive(Debug, thiserror::Error)]
pub enum SignOutError {
    /// The caller has no live sign-in on that device (or it is an API key,
    /// which is not a device): the same answer either way.
    #[error("not signed in on device {0}")]
    NotFound(String),
    /// The device is the caller's own: that is Sign out, not this.
    #[error("device {0} is this device")]
    ThisDevice(String),
    #[error("token store unavailable: {0}")]
    Store(String),
}

/// The device the session holding `token` runs on, if the token is live.
/// The device of the session `token` belongs to: a manage or media token
/// answers its parent's device, never its own reserved id.
async fn device_of_token(state: &AppState, token: &str) -> Result<Option<String>, SignOutError> {
    state
        .stores
        .session_device_for_token(token)
        .await
        .map_err(|e| SignOutError::Store(e.to_string()))
}

/// Signs `user` out of `device_id` at once (051 FR-802, V1597): every token
/// of theirs on it goes, with its media tokens, and its open connections
/// are told to re-check. Only `user`'s own tokens are ever touched, an API
/// key or a device they are not signed in on is `NotFound`, and the
/// caller's own device (the one `token` belongs to) is refused.
pub async fn sign_out_device(
    state: &AppState,
    user: UserId,
    user_name: &str,
    token: &str,
    device_id: &str,
) -> Result<(), SignOutError> {
    let refuse = |reason: &'static str, e: SignOutError| {
        metrics::counter!("pharos_device_sign_out_refused_total", "reason" => reason).increment(1);
        tracing::info!(
            account = user_name,
            device.id = device_id,
            reason,
            "device sign-out refused"
        );
        Err(e)
    };
    // An API key is not a signed-in device (V1597), even the caller's own.
    if device_id.starts_with(pharos_core::API_KEY_DEVICE_PREFIX) {
        return refuse(
            "not_signed_in",
            SignOutError::NotFound(device_id.to_owned()),
        );
    }
    match device_of_token(state, token).await?.as_deref() {
        // The caller's own session was revoked after it was let in: with
        // no device to tell apart, this could end another sign-in on the
        // caller's own device, so nothing goes.
        None => {
            return refuse(
                "caller_signed_out",
                SignOutError::NotFound(device_id.to_owned()),
            );
        }
        Some(own) if own == device_id => {
            return refuse(
                "this_device",
                SignOutError::ThisDevice(device_id.to_owned()),
            );
        }
        Some(_) => {}
    }
    let listed = devices_of(state, user)
        .await
        .map_err(SignOutError::Store)?
        .iter()
        .any(|d| d.id == device_id);
    if !listed {
        return refuse(
            "not_signed_in",
            SignOutError::NotFound(device_id.to_owned()),
        );
    }
    // The checks above stand again inside the delete: the caller still
    // signed in, on another device.
    let revoked = crate::services::auth::revoke_device_sessions_for(state, user, device_id, token)
        .await
        .map_err(|e| SignOutError::Store(e.to_string()))?;
    if revoked.sessions.is_empty() {
        // Gone between the list and the revoke: someone else got there, or
        // the caller itself was signed out meanwhile.
        let reason = match device_of_token(state, token).await {
            Ok(None) => "caller_signed_out",
            Ok(Some(own)) if own == device_id => "this_device",
            _ => "not_signed_in",
        };
        return refuse(reason, SignOutError::NotFound(device_id.to_owned()));
    }
    Ok(())
}

/// Signs `user` out of every device but the one `token` belongs to (051
/// FR-802, "Sign out everywhere else"). API keys stay, and so do this
/// session's media and manage tokens. Returns how many other devices the
/// revoke itself removed (a device another request signed out first is
/// not counted).
pub async fn sign_out_other_devices(
    state: &AppState,
    user: UserId,
    token: &str,
) -> Result<usize, SignOutError> {
    let revoked = crate::services::auth::revoke_other_sessions(
        state,
        user,
        // Gone by now: this session was signed out meanwhile, so nothing is
        // revoked on its behalf.
        Some(pharos_core::Keep::OrRevokeNothing(token)),
        crate::services::auth::RevokeCause::SignedOutByOwner,
    )
    .await
    .map_err(|e| SignOutError::Store(e.to_string()))?;
    // The sessions of other devices only: the revoke leaves out this one.
    Ok(revoked.sessions.len())
}

/// Sets the sound formats `device_id` is sent converted, for `user`, who must
/// be signed in on it. Answers the list as stored.
pub async fn set_own_converted_audio(
    state: &AppState,
    user: UserId,
    user_name: &str,
    device_id: &str,
    codecs: &[String],
) -> Result<Vec<String>, SetConvertedAudioError> {
    use pharos_store_sqlx::ServerConfigStore as _;
    if !is_signed_in_on(state, user, device_id)
        .await
        .map_err(SetConvertedAudioError::Store)?
    {
        tracing::info!(
            device.id = device_id,
            by.user = user_name,
            "device options refused: not an admin and not signed in on the device"
        );
        return Err(SetConvertedAudioError::NotSignedIn(device_id.to_string()));
    }
    let denied = normalise_denied_audio_codecs(codecs).inspect_err(|e| {
        tracing::info!(device.id = device_id, error = %e, "device audio deny list refused");
    })?;
    let json =
        serde_json::to_string(&denied).map_err(|e| SetConvertedAudioError::Store(e.to_string()))?;
    state
        .stores
        .set_named_config(&denied_audio_codecs_key(device_id), &json)
        .await
        .map_err(|e| SetConvertedAudioError::Store(e.to_string()))?;
    tracing::info!(
        device.id = device_id,
        by.user = user_name,
        by.role = "owner",
        denied = ?denied,
        "device audio deny list set"
    );
    Ok(denied)
}
