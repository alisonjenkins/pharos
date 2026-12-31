//! Jellyfin `/socket` WebSocket — multipurpose multiplex of `MessageType`
//! payloads. Phase 1 covers the SyncPlay subset so existing Jellyfin phone
//! and TV clients participate in pharos's improved group sync (V20).
//!
//! Non-SyncPlay messages (KeepAlive, Sessions, etc.) are accepted and
//! ignored — phase 2 will fan them out to the relevant subsystems.

use super::auth_extractor::{extract_token, AuthUser};
use super::socket_messages::{
    CommandData, GeneralCommandMessageData, GroupInfoData, GroupStateUpdate, GroupUpdateData,
    Inbound, LibraryUpdateInfoData, NowPlayingItemLite, Outbound, PlayQueueUpdate, PlayRequestData,
    PlayStateMessageData, QueuePlaylistItem, SessionPlayStateLite, SessionsBroadcastEntry,
    SyncPlayJoinData, SyncPlayPlayData, SyncPlaySeekData, UserDataChangeInfo,
};
use crate::state::{AppState, SocketBroadcast};
use actix_web::{web, HttpRequest, HttpResponse};
use actix_ws::{AggregatedMessage, Session};
use futures_util::StreamExt;
use pharos_core::TokenStore;
use pharos_jellyfin_api::dto::format_iso8601_ms;
use pharos_sync::{
    group::{GroupHandle, GroupMsg},
    messages::{GroupId, MemberId, QueueItemInfo, ServerMsg},
    registry::GroupRegistry,
    MemberSinks, SessionHub,
};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc, oneshot};

const POSITION_TICKS_PER_MS: u64 = 10_000;

fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Parse a `ScheduledTasksInfoStart` frame's `Data` — Jellyfin sends the string
/// `"<startDelayMs>,<intervalMs>"` (jellyfin-web uses `"1000,1000"`). Returns
/// the push interval in ms, floored at 500 (so a misbehaving client can't make
/// us spin), defaulting to 1000 when absent/unparseable.
fn parse_tasks_info_interval(data: &serde_json::Value) -> u64 {
    data.as_str()
        .and_then(|s| s.split(',').nth(1))
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(1000)
        .max(500)
}

/// Parse the `<startDelayMs>` half of a `*Start` frame's `Data`; 0 when
/// absent/unparseable.
fn parse_start_delay_ms(data: &serde_json::Value) -> u64 {
    data.as_str()
        .and_then(|s| s.split(',').next())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

/// Extract the `deviceId` query parameter from the `/socket` URL
/// (`/socket?api_key=…&deviceId=…`). Jellyfin clients put it in the query
/// string on the WS handshake; it is the stable session key the HTTP SyncPlay
/// handlers use to reach this socket via the [`SessionHub`].
fn device_id_from_query(qs: &str) -> Option<String> {
    qs.split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(k, _)| k.eq_ignore_ascii_case("deviceid"))
        .map(|(_, v)| percent_decode(v))
}

/// Minimal percent-decode for a query value (deviceIds are usually plain, but
/// may contain `%XX` escapes). Avoids pulling in a urlencoding crate.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(hi), Some(lo)) = (hi, lo) {
                    out.push((hi * 16 + lo) as u8);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Context the socket threads into [`translate_outbound`] so a `ServerMsg`
/// (which carries only relative timing) can be rendered as the absolute-time,
/// queue-aware Jellyfin wire shapes.
struct TranslateCtx<'a> {
    group_id: Option<GroupId>,
    /// Group wall-clock epoch (unix ms); `at_server_ms + epoch = When`.
    epoch_unix_ms: u64,
    /// The current queue item's `PlaylistItemId` — commands whose id doesn't
    /// match the client's loaded item are dropped, so every command carries it.
    current_pli: Option<&'a str>,
}

/// Why a `/socket` connection closed — set at every exit from the pump loop
/// (the compiler enforces this: the loop is an expression and every
/// `break 'pump` must supply a variant) so `syncplay: /socket disconnected`
/// names a cause instead of leaving it to be guessed from Loki silence.
enum SocketCloseCause {
    /// A rolling deploy drained this socket (`sockets_draining()` /
    /// `shutdown_signal()` fired).
    Drain,
    /// No client traffic for `IDLE_DROP`; the server-side keepalive gave up.
    IdleTimeout,
    /// A `send_outbound`/session write failed (TCP reset, backpressure, a
    /// half-closed peer).
    SendFailed,
    /// `stream.next()` returned `None` — the connection ended with no close
    /// frame (abrupt TCP close, proxy reset, LB idle-reap).
    StreamEnd,
    /// The peer sent a WebSocket close frame.
    PeerClose {
        code: Option<u16>,
        description: Option<String>,
    },
    /// The stream yielded a protocol/read error.
    ReadError(String),
}

impl SocketCloseCause {
    /// Stable label for the `cause` log field and the
    /// `pharos_syncplay_socket_closed_total{cause}` metric. Bounded
    /// cardinality — asserted distinct+stable in
    /// `socket_close_cause_labels_are_distinct`.
    fn label(&self) -> &'static str {
        match self {
            SocketCloseCause::Drain => "drain",
            SocketCloseCause::IdleTimeout => "idle_timeout",
            SocketCloseCause::SendFailed => "send_failed",
            SocketCloseCause::StreamEnd => "stream_end",
            SocketCloseCause::PeerClose { .. } => "peer_close",
            SocketCloseCause::ReadError(_) => "read_error",
        }
    }
}

/// Increment `pharos_syncplay_socket_closed_total{cause}` for the socket that
/// just closed. Split out from `handle_connection` so the disconnect path's
/// instrumentation is directly unit-testable without driving a real
/// WebSocket.
fn record_socket_closed(cause: &SocketCloseCause) {
    metrics::counter!(
        "pharos_syncplay_socket_closed_total",
        "cause" => cause.label(),
    )
    .increment(1);
}

pub fn register(cfg: &mut web::ServiceConfig) {
    cfg.route("/socket", web::get().to(ws_entry));
}

/// Cap on an inbound message, whole or fragmented. Both limits are set because
/// actix-ws allows a single frame up to 1 MiB unless told otherwise.
const MAX_INBOUND_BYTES: usize = 64 * 1024;

async fn ws_entry(
    req: HttpRequest,
    body: web::Payload,
    state: web::Data<AppState>,
    registry: web::Data<GroupRegistry>,
    hub: web::Data<SessionHub>,
    sinks: web::Data<MemberSinks>,
    user: AuthUser,
) -> Result<HttpResponse, actix_web::Error> {
    let (response, session, stream) = actix_ws::handle(&req, body)?;
    let stream = stream
        .max_frame_size(MAX_INBOUND_BYTES)
        .aggregate_continuations()
        .max_continuation_size(MAX_INBOUND_BYTES);
    let bus_rx = state.bus.subscribe();
    let user_id_str = user.0.id.0.simple().to_string();
    // `deviceId` (WS query string) is the key the HTTP SyncPlay handlers use to
    // reach this socket. Fall back to the member id when absent so a client
    // without one still gets a stable-per-connection key.
    //
    // B53 — fold the authenticated USER into the key. jellyfin-web derives its
    // deviceId from the browser (identical across same-UA installs), so two
    // different users on the same browser would otherwise collide into one
    // SyncPlay member and fight over the socket (disconnect/reconnect war,
    // observed live: Alison+Lace+Jana on Firefox). Must match
    // `AuthSession::sync_key` on the HTTP command path exactly.
    //
    // jellyfin-web 12 opens `/socket?ApiKey=<token>` with no `deviceId`, so
    // fall back to the device the token was issued to — the same value the
    // client sends as `DeviceId` on its HTTP calls.
    let query_device = device_id_from_query(req.query_string());
    let device_id = match query_device {
        Some(d) => Some(d),
        None => match extract_token(&req) {
            Some(token) => state.stores.device_for_token(&token).await.map_err(|e| {
                tracing::warn!(error = %e, "socket: token device lookup failed");
                actix_web::error::ErrorServiceUnavailable("auth store unavailable, retry")
            })?,
            None => None,
        },
    }
    .map(|d| format!("{user_id_str}:{d}"));
    actix_web::rt::spawn(handle_connection(
        session,
        stream,
        state.clone(),
        registry.get_ref().clone(),
        hub.get_ref().clone(),
        sinks.get_ref().clone(),
        device_id,
        bus_rx,
        user.0,
    ));
    Ok(response)
}

/// What a `SyncPlayCreateGroup` or `SyncPlayJoinGroup` frame needs to decide
/// whether the socket's user may create or join (V201), and where to say no.
struct JoinGate<'a> {
    state: &'a AppState,
    user: &'a pharos_core::User,
    out: &'a mpsc::Sender<ServerMsg>,
}

#[allow(clippy::too_many_arguments)]
async fn handle_connection<S>(
    mut session: Session,
    mut stream: S,
    state: web::Data<AppState>,
    registry: GroupRegistry,
    hub: SessionHub,
    sinks: MemberSinks,
    device_id: Option<String>,
    mut bus_rx: broadcast::Receiver<SocketBroadcast>,
    user: pharos_core::User,
) where
    S: futures_util::Stream<Item = Result<AggregatedMessage, actix_ws::ProtocolError>> + Unpin,
{
    let member_name = user.name.clone();
    let bound_user_id = user.id.0.simple().to_string();
    let is_admin = user.policy.admin;
    let started = Instant::now();
    let viewer = crate::cast_sessions::ViewerInfo {
        user_id: user.id,
        is_admin,
    };
    let (out_tx, mut out_rx) = mpsc::channel::<ServerMsg>(64);
    let mut current_group: Option<GroupHandle> = None;
    // Register this socket so HTTP SyncPlay handlers can reach it by deviceId.
    // Fall back to a random key when the client sent no deviceId (such a client
    // can't be reached by HTTP anyway). The hub owns a STABLE member id per
    // device across reconnects.
    let device_key = device_id.unwrap_or_else(|| format!("anon-{}", MemberId::new()));
    let reg = hub.register(device_key.clone(), member_name.clone(), out_tx.clone());
    let member_id = reg.member_id;
    let conn_gen = reg.gen;
    // Register this socket's sink in the per-replica delivery table. Safe to do
    // before any group join: the actor only ever delivers to members in its
    // roster, so an unrostered sink receives nothing until AddMember admits it.
    // On a reconnect this replaces the stale sink with the fresh one.
    sinks.insert(member_id, conn_gen, out_tx.clone());
    // Jellyfin-wire context derived from the ServerMsg stream: the current
    // group id (from `Joined`) and the current queue item's PlaylistItemId
    // (from `PlayQueue`), both needed to shape outbound commands.
    let mut current_group_id: Option<GroupId> = None;
    let mut current_pli: Option<String> = None;
    // Reconnect into an existing group: refresh the group's sink to THIS socket
    // and re-sync. Membership survived the disconnect, so no re-Join is needed.
    //
    // B24 — when the HUB has no group (this process restarted since the device
    // last joined), fall back to the PERSISTED snapshots: member ids are
    // deterministic per device, so a snapshot naming this member proves the
    // membership. Re-attach + hydrate (get_or_create runs the takeover path)
    // and resync — the watch party survives the deploy without the client
    // even knowing.
    let mut initial_group = reg.group;
    if initial_group.is_none() {
        if let Some(gid) =
            crate::sync_recovery::find_persisted_group(&state.stores, member_id).await
        {
            if let Ok(h) = registry.get_or_create(gid).await {
                hub.attach_group(&device_key, h.clone());
                tracing::info!(
                    device_id = %device_key, %member_id, group = %gid,
                    "syncplay: recovered persisted membership after restart"
                );
                initial_group = Some(h);
            }
        }
    }
    if let Some(group) = initial_group {
        current_group_id = Some(group.group_id);
        // Sink already refreshed in MemberSinks above; ask the actor to re-send
        // the catch-up so the reconnected client re-syncs to current state.
        let _ = group
            .tx
            .send(GroupMsg::ResyncMember {
                member_id,
                user: Some(user.id),
            })
            .await;
        tracing::info!(device_id = %device_key, %member_id, group = %group.group_id, "syncplay: /socket reconnected into existing group");
    } else {
        tracing::info!(
            device_id = %device_key,
            %member_id,
            user = %member_name,
            "syncplay: /socket connected + registered in hub"
        );
    }
    // Real Jellyfin sends ForceKeepAlive on open; jellyfin-web only starts its
    // client-side KeepAlive timer after receiving it, so without this the socket
    // is dropped/churned. Data = the server's idle-timeout seconds.
    {
        let out = Outbound::new("ForceKeepAlive", serde_json::json!(60));
        let _ = send_outbound(&mut session, &out).await;
    }
    // P23 — server-initiated keep-alive. Tick every 30 s; track the
    // last time we observed client traffic so a peer that stopped
    // responding (TCP black-holed) gets dropped instead of leaking
    // file descriptors.
    let mut keepalive_tick = tokio::time::interval(std::time::Duration::from_secs(30));
    keepalive_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_client_seen = Instant::now();
    const IDLE_DROP: std::time::Duration = std::time::Duration::from_secs(120);

    // `ScheduledTasksInfo` push subscription. `None` until the client sends
    // `ScheduledTasksInfoStart`; set to a ticking interval while subscribed so
    // the dashboard's Scheduled Tasks panel animates a live scan bar without
    // polling. Cleared on `ScheduledTasksInfoStop` / disconnect.
    let mut tasks_info_tick: Option<tokio::time::Interval> = None;
    // `Sessions` push subscription (`SessionsStart`/`SessionsStop`). Each push
    // carries the same per-caller view as `GET /Sessions`.
    let mut sessions_tick: Option<tokio::time::Interval> = None;
    // `ActivityLogEntry` push subscription; only ever true for admins, like
    // `GET /System/ActivityLog/Entries`.
    let mut activity_subscribed = false;

    let close_cause = 'pump: loop {
        // React to a socket-drain at once: close so the client reconnects to
        // the already-Ready new pod instead of riding its post-deploy
        // exponential backoff. Gated on `sockets_draining()` (fired AFTER the
        // LB drain), NOT `is_shutting_down()` — closing at SIGTERM, before the
        // pod leaves the Service, would bounce the reconnect back here. The
        // top-of-loop poll catches a signal that fired between selects; the
        // `notified()` arm makes the common case instant.
        if crate::state::sockets_draining() {
            break 'pump SocketCloseCause::Drain;
        }
        tokio::select! {
            biased;
            _ = crate::state::shutdown_signal().notified() => {
                break 'pump SocketCloseCause::Drain;
            }
            _ = keepalive_tick.tick() => {
                if last_client_seen.elapsed() > IDLE_DROP {
                    break 'pump SocketCloseCause::IdleTimeout;
                }
                let out = Outbound::new("KeepAlive", serde_json::Value::Null);
                if send_outbound(&mut session, &out).await.is_err() {
                    break 'pump SocketCloseCause::SendFailed;
                }
            }
            // Live scan-progress push. Only armed after ScheduledTasksInfoStart;
            // when `None` this branch parks forever so it never fires. The
            // interval's first tick is immediate, so a fresh subscription gets a
            // snapshot at once.
            _ = async {
                match tasks_info_tick.as_mut() {
                    Some(t) => { t.tick().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {
                let out = Outbound::new(
                    "ScheduledTasksInfo",
                    serde_json::Value::Array(
                        crate::api::jellyfin::admin::task_info_json(&state),
                    ),
                );
                if send_outbound(&mut session, &out).await.is_err() {
                    break 'pump SocketCloseCause::SendFailed;
                }
            }
            _ = async {
                match sessions_tick.as_mut() {
                    Some(t) => { t.tick().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {
                match crate::api::jellyfin::sessions::visible_sessions(
                    &state, user.id, is_admin,
                ).await {
                    Ok(list) => {
                        let mut out = Outbound::new(
                            "Sessions",
                            serde_json::to_value(&list).unwrap_or_else(|_| serde_json::json!([])),
                        );
                        if let Some(directory) = &state.cast_directory {
                            append_virtual_sessions(&mut out, directory.as_ref(), &viewer);
                        }
                        if send_outbound(&mut session, &out).await.is_err() {
                            break 'pump SocketCloseCause::SendFailed;
                        }
                    }
                    Err(e) => tracing::warn!(error = %e, "socket: Sessions push snapshot failed"),
                }
            }
            Some(server_msg) = out_rx.recv() => {
                // Cache the wire context this ServerMsg carries.
                match &server_msg {
                    ServerMsg::Joined { group_id, .. } => current_group_id = Some(*group_id),
                    ServerMsg::PlayQueue { items, playing_index, .. } => {
                        current_pli = items.get(*playing_index).map(|i| i.playlist_item_id.clone());
                    }
                    _ => {}
                }
                let epoch = current_group
                    .as_ref()
                    .map(|h| h.epoch_unix_ms)
                    .or_else(|| hub.epoch_of(&device_key))
                    .unwrap_or(0);
                let ctx = TranslateCtx {
                    group_id: current_group_id.or_else(|| current_group.as_ref().map(|h| h.group_id)),
                    epoch_unix_ms: epoch,
                    current_pli: current_pli.as_deref(),
                };
                if let Some(out) = translate_outbound(server_msg, &ctx) {
                    // Trace every SyncPlay message the socket pushes to a
                    // client (group updates + commands). Debug-level: silent at
                    // the default filter, but invaluable when diagnosing a
                    // "group won't sync" report — it shows exactly what reached
                    // each device. `kind` is the GroupUpdate `Type` or the
                    // command name, whichever the payload carries.
                    let kind = out
                        .data
                        .get("Type")
                        .and_then(|v| v.as_str())
                        .or_else(|| out.data.get("Command").and_then(|v| v.as_str()))
                        .unwrap_or("");
                    tracing::debug!(device_id = %device_key, msg = %out.message_type, kind, "syncplay: → client");
                    if send_outbound(&mut session, &out).await.is_err() {
                        break 'pump SocketCloseCause::SendFailed;
                    }
                }
            }
            broadcast_msg = bus_rx.recv() => {
                // Lagged means the broadcast buffer overran this
                // subscriber. Stay connected; the next library refresh
                // will sync the client anyway.
                let Ok(b) = broadcast_msg else { continue };
                if matches!(b, SocketBroadcast::ActivityLogEntry { .. }) && !activity_subscribed {
                    continue;
                }
                // V9: UserDataChanged + PlaybackProgress are scoped
                // to one user. Drop the broadcast on this socket
                // unless the bound bearer matches — otherwise user A
                // learns user B watched item 42 (info leak across
                // tenants).
                if let SocketBroadcast::UserDataChanged { user_id, .. } = &b {
                    if user_id != &bound_user_id {
                        continue;
                    }
                }
                if let SocketBroadcast::PlaybackProgress { user_id, .. } = &b {
                    if user_id != &bound_user_id {
                        continue;
                    }
                }
                if is_for_another_device(&b, &device_key) {
                    continue;
                }
                if let Some(mut out) = translate_broadcast(b) {
                    if let Some(directory) = &state.cast_directory {
                        append_virtual_sessions(&mut out, directory.as_ref(), &viewer);
                    }
                    if send_outbound(&mut session, &out).await.is_err() {
                        break 'pump SocketCloseCause::SendFailed;
                    }
                }
            }
            frame = stream.next() => {
                let Some(frame) = frame else { break 'pump SocketCloseCause::StreamEnd };
                // Any incoming frame counts as client liveness.
                last_client_seen = Instant::now();
                match frame {
                    Ok(AggregatedMessage::Text(txt)) => {
                        let inbound: Inbound = match serde_json::from_str(&txt) {
                            Ok(v) => v,
                            Err(_) => continue 'pump,
                        };
                        // KeepAlive: reply in-line. The Jellyfin clients
                        // close the socket after ~10 s of silence; this
                        // pong keeps it open.
                        if inbound.message_type == "KeepAlive" {
                            let out = Outbound::new(
                                "KeepAlive",
                                serde_json::Value::Null,
                            );
                            if send_outbound(&mut session, &out).await.is_err() {
                                break 'pump SocketCloseCause::SendFailed;
                            }
                            // T83 — forward as a liveness beacon so the group's
                            // ghost prune (MEMBER_TTL_MS) never reaps a member
                            // whose socket is demonstrably alive. jellyfin-web
                            // KeepAlives every ~30s — cheap, non-persisting.
                            if let Some(g) = hub
                                .resolve(&device_key)
                                .and_then(|s| s.group)
                            {
                                let _ = g.tx.send(GroupMsg::MemberPing { member_id }).await;
                            }
                            continue 'pump;
                        }
                        // Scheduled-tasks live-progress subscription. Handled
                        // inline (like KeepAlive) because it drives this socket's
                        // per-connection ticker, which handle_inbound can't reach.
                        if inbound.message_type == "ScheduledTasksInfoStart" {
                            let interval_ms = parse_tasks_info_interval(&inbound.data);
                            let mut iv = tokio::time::interval(
                                std::time::Duration::from_millis(interval_ms),
                            );
                            iv.set_missed_tick_behavior(
                                tokio::time::MissedTickBehavior::Skip,
                            );
                            tasks_info_tick = Some(iv);
                            continue 'pump;
                        }
                        if inbound.message_type == "ScheduledTasksInfoStop" {
                            tasks_info_tick = None;
                            continue 'pump;
                        }
                        if inbound.message_type == "SessionsStart" {
                            let interval_ms = parse_tasks_info_interval(&inbound.data);
                            let delay_ms = parse_start_delay_ms(&inbound.data);
                            let mut iv = tokio::time::interval_at(
                                tokio::time::Instant::now()
                                    + std::time::Duration::from_millis(delay_ms),
                                std::time::Duration::from_millis(interval_ms),
                            );
                            iv.set_missed_tick_behavior(
                                tokio::time::MissedTickBehavior::Skip,
                            );
                            sessions_tick = Some(iv);
                            continue 'pump;
                        }
                        if inbound.message_type == "ActivityLogEntryStart" {
                            activity_subscribed = is_admin;
                            continue 'pump;
                        }
                        if inbound.message_type == "ActivityLogEntryStop" {
                            activity_subscribed = false;
                            continue 'pump;
                        }
                        if inbound.message_type == "SessionsStop" {
                            sessions_tick = None;
                            continue 'pump;
                        }
                        handle_inbound(
                            inbound,
                            &mut current_group,
                            member_id,
                            &member_name,
                            &registry,
                            started,
                            JoinGate { state: &state, user: &user, out: &out_tx },
                        )
                        .await;
                    }
                    Ok(AggregatedMessage::Ping(p)) => {
                        let _ = session.pong(&p).await;
                    }
                    Ok(AggregatedMessage::Close(reason)) => {
                        break 'pump SocketCloseCause::PeerClose {
                            code: reason.as_ref().map(|r| u16::from(r.code)),
                            description: reason.and_then(|r| r.description),
                        };
                    }
                    Err(e) => break 'pump SocketCloseCause::ReadError(e.to_string()),
                    Ok(_) => {}
                }
            }
        }
    };
    let drain_close = matches!(close_cause, SocketCloseCause::Drain);

    // #1 — a drain-initiated close: tell the client explicitly (WS 1012
    // Service Restart) so it reconnects NOW, rather than letting the socket
    // linger until its idle timeout. The B26 branch below then returns early
    // and preserves the membership for the new pod to recover. Depends on the
    // pod having already left the Service endpoints (chart preStop delay), so
    // the reconnect lands on the new pod, not this draining one.
    if drain_close {
        tracing::info!(
            device_id = %device_key, %member_id,
            "syncplay: draining — closing /socket so the client reconnects to the new pod"
        );
        metrics::counter!("pharos_syncplay_socket_drain_close_total").increment(1);
        let _ = session
            .clone()
            .close(Some(actix_ws::CloseCode::Restart.into()))
            .await;
    }
    record_socket_closed(&close_cause);
    let close_code = match &close_cause {
        SocketCloseCause::PeerClose { code, .. } => *code,
        _ => None,
    };
    let close_reason = match &close_cause {
        SocketCloseCause::PeerClose {
            description: Some(d),
            ..
        } if !d.is_empty() => Some(d.as_str()),
        _ => None,
    };
    let read_error = match &close_cause {
        SocketCloseCause::ReadError(e) => Some(e.as_str()),
        _ => None,
    };
    tracing::info!(
        device_id = %device_key,
        %member_id,
        user = %member_name,
        cause = close_cause.label(),
        close_code,
        close_reason,
        read_error,
        lifetime_ms = started.elapsed().as_millis() as u64,
        since_client_ms = last_client_seen.elapsed().as_millis() as u64,
        "syncplay: /socket disconnected"
    );
    // B26 — a socket that broke because WE are draining (SIGTERM: rolling
    // deploy) must NOT dismantle the membership: the whole point of the
    // persisted snapshot is that the next process recovers it. Removing the
    // member here emptied the group during the drain, and the emptying actor
    // deleted its own snapshot — recovery found nothing.
    if crate::state::is_shutting_down() {
        return;
    }
    // WS-native path (vestigial phone/TV clients): its group lives only in
    // `current_group`, so remove immediately (sink + roster).
    if let Some(h) = current_group.take() {
        // B56 — gen-fence even the WS-native immediate teardown: a fast
        // reconnect that already registered a newer sink under this member_id
        // must not have it wiped by this older socket's disconnect.
        if hub.conn_gen(&device_key) == Some(conn_gen) {
            let _ = h.tx.send(GroupMsg::RemoveMember { member_id }).await;
        }
        sinks.remove(member_id, conn_gen);
    }
    // HTTP path: membership lives in the hub and must SURVIVE this disconnect so
    // a reconnect (jellyfin-web reconnects its socket constantly) re-attaches
    // instead of orphaning the member. But the member's socket is GONE now, so
    // it can no longer ack a readiness gate — tell the group immediately so the
    // gate resolves for the still-connected members instead of freezing for the
    // 20s grace (and then the 30s anti-wedge). The member stays in the roster; a
    // reconnect within the grace re-marks it connected, otherwise the grace
    // teardown below removes it. Gen-fenced: a newer socket that already
    // reconnected (bumped conn_gen) supersedes this drop, so skip it then. This
    // is the fix for the live "one friend's flaky connection freezes the whole
    // group" wedge (Loki: `readiness gate timed out` while a member's socket
    // flapped and its HTTP Ready/Pause/Seek were dropped for minutes).
    if hub.conn_gen(&device_key) == Some(conn_gen) {
        if let Some(group) = hub.resolve(&device_key).and_then(|s| s.group) {
            let _ = group
                .tx
                .send(GroupMsg::MemberSocketLost { member_id })
                .await;
        }
    }
    // Schedule a generation-guarded teardown: if a newer socket connects within
    // the grace window it bumps the generation and this no-ops; otherwise the
    // member is removed. The sink is only dropped when the teardown actually
    // fires — a reconnect re-inserted a fresh sink under the same member id,
    // which must not be wiped.
    const RECONNECT_GRACE: std::time::Duration = crate::group_ops::SOCKET_LOSS_GRACE;
    let hub2 = hub.clone();
    let dev2 = device_key.clone();
    let sinks2 = sinks.clone();
    let state2 = state.clone();
    let owner = uuid::Uuid::parse_str(&bound_user_id)
        .ok()
        .map(pharos_core::UserId);
    actix_web::rt::spawn(async move {
        tokio::time::sleep(RECONNECT_GRACE).await;
        // B26 — re-check at fire time: a drain that began during the grace
        // window must also leave the membership for the next process.
        if crate::state::is_shutting_down() {
            return;
        }
        expire_membership(&state2, &hub2, &sinks2, &dev2, conn_gen, member_id, owner).await;
    });
    let _ = session.clone().close(None).await;
}

/// The reconnect grace ran out with no newer socket: remove the member. A
/// member whose seat is cast to a TV takes the cast with it (`owner_left`),
/// since the seat must not outlive the member it stands for.
pub async fn expire_membership(
    state: &AppState,
    hub: &SessionHub,
    sinks: &MemberSinks,
    device_key: &str,
    conn_gen: u64,
    member_id: MemberId,
    user: Option<pharos_core::UserId>,
) {
    let Some(group) = hub.remove_if_current_gen(device_key, conn_gen) else {
        return;
    };
    if let (Some(service), Some(user)) = (state.cast.service(), user) {
        let casting = service
            .snapshot()
            .await
            .iter()
            .any(|c| c.owner == user && c.owner_member == member_id);
        if casting {
            service
                .stop(user, pharos_cast::events::CastReason::OwnerLeft)
                .await;
            let _ = state.bus.send(SocketBroadcast::CastChanged);
        }
    }
    let _ = group.tx.send(GroupMsg::RemoveMember { member_id }).await;
    sinks.remove(member_id, conn_gen);
}

async fn handle_inbound(
    inbound: Inbound,
    current_group: &mut Option<GroupHandle>,
    member_id: MemberId,
    member_name: &str,
    registry: &GroupRegistry,
    started: Instant,
    gate: JoinGate<'_>,
) {
    let _ = started;
    match inbound.message_type.as_str() {
        "SyncPlayCreateGroup" => {
            if current_group.is_some() {
                return;
            }
            if !super::syncplay::sync_play_allows(
                gate.user,
                super::syncplay::SyncPlayNeed::Create,
                "socket",
            ) {
                let _ = gate.out.send(ServerMsg::NotInGroup).await;
                return;
            }
            let handle = match registry.create().await {
                Ok(h) => h,
                Err(_) => return,
            };
            join_via_handle(handle, current_group, member_id, member_name, gate.user.id).await;
        }
        "SyncPlayJoinGroup" => {
            let Ok(data) = serde_json::from_value::<SyncPlayJoinData>(inbound.data) else {
                return;
            };
            let group_id = GroupId(data.group_id);
            let handle = match registry.get_or_create(group_id).await {
                Ok(h) => h,
                Err(_) => return,
            };
            if !super::syncplay::may_join(
                gate.state,
                gate.user,
                &handle,
                super::syncplay::GroupHiddenRoute::Socket,
            )
            .await
            {
                let _ = gate.out.send(ServerMsg::NotInGroup).await;
                return;
            }
            join_via_handle(handle, current_group, member_id, member_name, gate.user.id).await;
        }
        "SyncPlayLeaveGroup" => {
            if let Some(h) = current_group.take() {
                let _ = h.tx.send(GroupMsg::RemoveMember { member_id }).await;
            }
        }
        "SyncPlayPlay" => {
            let Some(h) = current_group else { return };
            let data: SyncPlayPlayData =
                serde_json::from_value(inbound.data).unwrap_or(SyncPlayPlayData {
                    playback_position_ticks: 0,
                });
            let _ =
                h.tx.send(GroupMsg::LeaderPlay {
                    sender: member_id,
                    position_ms: data.playback_position_ticks / POSITION_TICKS_PER_MS,
                })
                .await;
        }
        "SyncPlayPause" => {
            let Some(h) = current_group else { return };
            let _ = h.tx.send(GroupMsg::LeaderPause { sender: member_id }).await;
        }
        "SyncPlayUnpause" => {
            // A RESUME verb — must not fold into Pause (the old mapping inverted
            // it). Route to the shared Unpause so it resumes the group (gating
            // only on any members still buffering), the counterpart to Pause.
            let Some(h) = current_group else { return };
            let _ = h.tx.send(GroupMsg::Unpause { sender: member_id }).await;
        }
        "SyncPlaySeek" => {
            let Some(h) = current_group else { return };
            let Ok(data) = serde_json::from_value::<SyncPlaySeekData>(inbound.data) else {
                return;
            };
            let _ =
                h.tx.send(GroupMsg::LeaderSeek {
                    sender: member_id,
                    position_ms: data.position_ticks / POSITION_TICKS_PER_MS,
                })
                .await;
        }
        "SyncPlayBuffering" => {
            let Some(h) = current_group else { return };
            let _ =
                h.tx.send(GroupMsg::BufferingStart {
                    member_id,
                    position_ms: 0,
                    // Socket-frame variant carries no PlaylistItemId (stock
                    // jellyfin-web posts Buffering over HTTP, not here).
                    playlist_item_id: None,
                })
                .await;
        }
        "SyncPlayReady" => {
            let Some(h) = current_group else { return };
            let _ = h.tx.send(GroupMsg::BufferingEnd { member_id }).await;
        }
        // KeepAlive, Sessions, etc. — phase 2.
        _ => {}
    }
}

async fn join_via_handle(
    handle: GroupHandle,
    current_group: &mut Option<GroupHandle>,
    member_id: MemberId,
    member_name: &str,
    user: pharos_core::UserId,
) {
    // The member's sink is already in the replica's MemberSinks (registered on
    // socket connect), so AddMember carries no sink — it just admits the member.
    let (reply_tx, reply_rx) = oneshot::channel();
    if handle
        .tx
        .send(GroupMsg::AddMember {
            member_id,
            name: member_name.to_string(),
            user: Some(user),
            reply: reply_tx,
        })
        .await
        .is_err()
    {
        return;
    }
    if reply_rx.await.is_err() {
        return;
    }
    // The group actor sends `ServerMsg::Joined` to our sink (see AddMember), so
    // the client's GroupJoined notification flows through `translate_outbound`
    // uniformly with the HTTP-driven path — no manual self-emit needed.
    *current_group = Some(handle);
}

/// Map the engine's snake_case queue reason to Jellyfin's `PlayQueueUpdateReason`
/// (the value jellyfin-web's QueueCore switches on).
fn play_queue_reason(r: &str) -> String {
    match r {
        // A late joiner loads the playlist fresh at the group's current
        // position — Jellyfin's "NewPlaylist" does exactly that.
        "new_playlist" | "user_joined" => "NewPlaylist",
        "set_current_item" => "SetCurrentItem",
        "queue" => "Queue",
        "queue_next" => "QueueNext",
        "remove_items" => "RemoveItems",
        "move_item" => "MoveItem",
        "next_item" => "NextItem",
        "previous_item" => "PreviousItem",
        "repeat_mode" => "RepeatMode",
        "shuffle_mode" => "ShuffleMode",
        _ => "NewPlaylist",
    }
    .to_string()
}

/// A `SyncPlayCommand` (`SendCommand`) with the absolute-time + queue fields the
/// Jellyfin client requires.
/// `Guid.Empty` in Jellyfin's simple (dashless) form — the value real
/// Jellyfin sends for "no playlist item" and what we fall back to for a
/// group id before the join settles. Strict SDK clients parse it fine.
const EMPTY_GUID: &str = "00000000000000000000000000000000";

fn command(
    ctx: &TranslateCtx,
    kind: &'static str,
    at_server_ms: u64,
    position_ms: Option<u64>,
) -> Option<Outbound> {
    let when = format_iso8601_ms(ctx.epoch_unix_ms as i64 + at_server_ms as i64);
    Some(Outbound::new(
        "SyncPlayCommand",
        serde_json::to_value(CommandData {
            // GroupId/When/EmittedAt/PlaylistItemId are non-nullable in the
            // C# SendCommand — always emitted (kotlin apps fail otherwise).
            group_id: ctx
                .group_id
                .map(|g| g.to_string())
                .unwrap_or_else(|| EMPTY_GUID.to_string()),
            command: kind,
            position_ticks: position_ms.map(|p| p * POSITION_TICKS_PER_MS),
            when,
            emitted_at: format_iso8601_ms(unix_now_ms()),
            playlist_item_id: ctx
                .current_pli
                .map(str::to_string)
                .unwrap_or_else(|| EMPTY_GUID.to_string()),
        })
        .ok()?,
    ))
}

/// A `SyncPlayGroupUpdate` envelope: `{ GroupId, Type, Data }`.
fn group_update(
    ctx: &TranslateCtx,
    kind: &'static str,
    data: serde_json::Value,
) -> Option<Outbound> {
    Some(Outbound::new(
        "SyncPlayGroupUpdate",
        serde_json::to_value(GroupUpdateData {
            kind,
            group_id: ctx.group_id.map(|g| g.to_string()).unwrap_or_default(),
            data,
        })
        .ok()?,
    ))
}

fn translate_outbound(msg: ServerMsg, ctx: &TranslateCtx) -> Option<Outbound> {
    match msg {
        ServerMsg::Play {
            by: _,
            at_server_ms,
            position_ms,
        } => command(ctx, "Unpause", at_server_ms, Some(position_ms)),
        // Pause MUST carry PositionTicks: jellyfin-web's schedulePause seeks
        // to the command's position after pausing, so a missing value seeks
        // the client to 0:00.
        ServerMsg::Pause {
            by: _,
            at_server_ms,
            position_ms,
        } => command(ctx, "Pause", at_server_ms, Some(position_ms)),
        ServerMsg::Seek {
            by: _,
            at_server_ms,
            position_ms,
        } => command(ctx, "Seek", at_server_ms, Some(position_ms)),
        ServerMsg::Joined {
            group_id: gid,
            members,
            group_name,
            state,
            ..
        } => {
            let info = GroupInfoData {
                group_id: gid.to_string(),
                group_name,
                state: state.as_jellyfin_str(),
                participants: members.into_iter().map(|m| m.name).collect(),
                last_updated_at: format_iso8601_ms(unix_now_ms()),
            };
            // Use the joined group's id even if ctx hasn't cached it yet.
            Some(Outbound::new(
                "SyncPlayGroupUpdate",
                serde_json::to_value(GroupUpdateData {
                    kind: "GroupJoined",
                    group_id: gid.to_string(),
                    data: serde_json::to_value(info).ok()?,
                })
                .ok()?,
            ))
        }
        ServerMsg::MemberJoined { member } => {
            group_update(ctx, "UserJoined", serde_json::Value::String(member.name))
        }
        ServerMsg::MemberLeft { member_id, name } => group_update(
            ctx,
            "UserLeft",
            // B37 — jellyfin-web renders this string verbatim in the "left
            // the group" toast; real Jellyfin sends the USERNAME. The uuid is
            // only a last-resort fallback for a nameless (hydrated-legacy)
            // roster entry.
            serde_json::Value::String(if name.is_empty() {
                member_id.to_string()
            } else {
                name
            }),
        ),
        ServerMsg::StateUpdate { state, reason } => group_update(
            ctx,
            "StateUpdate",
            serde_json::to_value(GroupStateUpdate {
                state: state.as_jellyfin_str(),
                reason,
            })
            .ok()?,
        ),
        ServerMsg::PlayQueue {
            reason,
            items,
            playing_index,
            start_position_ms,
            is_playing,
            repeat_mode,
            shuffle_mode,
            last_update_unix_ms,
        } => {
            let update = PlayQueueUpdate {
                reason: play_queue_reason(&reason),
                // Stable per-queue-version timestamp from the engine — NOT
                // `unix_now_ms()`. A catch-up re-send carries the same value so
                // jellyfin-web's `LastUpdate <=` guard drops the duplicate
                // instead of restarting playback (→ "no active player").
                last_update: format_iso8601_ms(last_update_unix_ms as i64),
                playlist: items
                    .into_iter()
                    .map(|i: QueueItemInfo| QueuePlaylistItem {
                        item_id: i.item_id,
                        playlist_item_id: i.playlist_item_id,
                    })
                    .collect(),
                playing_item_index: playing_index,
                start_position_ticks: start_position_ms * POSITION_TICKS_PER_MS,
                is_playing,
                shuffle_mode,
                repeat_mode,
            };
            group_update(ctx, "PlayQueue", serde_json::to_value(update).ok()?)
        }
        // Leadership is purely a pharos-engine concept. Jellyfin's SyncPlay is
        // server-authoritative and has NO leader — no client (jellyfin-web,
        // phone, or TV) implements a `LeaderChanged` GroupUpdateType, so every
        // one of them logs `processGroupUpdate: command LeaderChanged not
        // recognised` (a console.error) on receipt. It drives nothing client
        // side, so don't emit it: keep the election internal and the client
        // console clean.
        ServerMsg::LeaderChange { .. } => None,
        // Group tracks are native-only (V396): Jellyfin's SyncPlay has no
        // track sync, so jellyfin-web members are never told. Nor has it an
        // "Up next" to hold (B1027).
        // Nor reactions (FR-907).
        ServerMsg::Tracks { .. }
        | ServerMsg::MemberTracks { .. }
        | ServerMsg::NextHeld { .. }
        | ServerMsg::Reacted { .. } => None,
        // B24 — the session sent a group command but the server has no
        // membership for it (unrecoverable: no persisted snapshot names it).
        // jellyfin-web handles NotInGroup by disabling SyncPlay locally — a
        // visible clean exit instead of a silent one-sided desync.
        ServerMsg::NotInGroup => group_update(ctx, "NotInGroup", serde_json::Value::Null),
        // V582 — Jellyfin's SyncPlayManager.JoinGroup answers a join to an
        // unknown group with GroupId = Guid.Empty and Data = "".
        ServerMsg::GroupDoesNotExist => Some(Outbound::new(
            "SyncPlayGroupUpdate",
            serde_json::to_value(GroupUpdateData {
                kind: "GroupDoesNotExist",
                group_id: uuid::Uuid::nil().to_string(),
                data: serde_json::Value::String(String::new()),
            })
            .ok()?,
        )),
        // B25 — leave acknowledgement to the leaver; jellyfin-web exits
        // SyncPlay mode (disableSyncPlay) on this.
        ServerMsg::GroupLeft => group_update(ctx, "GroupLeft", serde_json::Value::Null),
        ServerMsg::Welcome { .. } | ServerMsg::Pong { .. } | ServerMsg::Error { .. } => None,
    }
}

async fn send_outbound(session: &mut Session, msg: &Outbound) -> Result<(), actix_ws::Closed> {
    let s = serde_json::to_string(msg).map_err(|_| actix_ws::Closed)?;
    session.text(s).await
}

/// Translate a server-side `SocketBroadcast` into a Jellyfin-shaped
/// `Outbound`. T40 phase 2 — keeps the wire format identical to what
/// jellyfin-web expects when it subscribes via Sessions/LibraryChanged.
/// Add the TVs `viewer` may see to a `Sessions` patch, built from the same
/// projection `GET /Sessions` uses so both surfaces carry identical values.
fn append_virtual_sessions(
    out: &mut Outbound,
    directory: &dyn crate::cast_sessions::CastDirectory,
    viewer: &crate::cast_sessions::ViewerInfo,
) {
    if out.message_type != "Sessions" {
        return;
    }
    let Some(entries) = out.data.as_array_mut() else {
        return;
    };
    for tv in crate::cast_sessions::visible_sessions(directory, viewer) {
        match serde_json::to_value(SessionsBroadcastEntry::from(&tv)) {
            Ok(v) => entries.push(v),
            Err(e) => {
                tracing::warn!(tv = %tv.device_name, error = %e, "cast: virtual session not serialisable; omitted from Sessions patch");
            }
        }
    }
}

/// A `DeviceCommand` addressed to some other device's socket; every other
/// broadcast is for everyone.
fn is_for_another_device(b: &SocketBroadcast, device_key: &str) -> bool {
    matches!(b, SocketBroadcast::DeviceCommand { device_key: to, .. } if to != device_key)
}

/// `Data` of the `RefreshProgress` push. Fields are declared in the order of
/// their PascalCase names, which is the order the former `serde_json::json!`
/// map serialized to (keys sorted), so the bytes are unchanged. `progress` is
/// owned because it is the formatted, clamped percent string; the wire value
/// must stay a string (jellyfin-web does `parseFloat` on it).
#[derive(serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct RefreshProgressDto<'a> {
    item_id: &'a str,
    progress: String,
}

pub(crate) fn translate_broadcast(b: SocketBroadcast) -> Option<Outbound> {
    match b {
        SocketBroadcast::LibraryChanged { added, removed } => {
            // LIB-A4 — surface the scan deltas in the arrays jellyfin-web
            // reads to refresh surgically. `IsEmpty` mirrors Jellyfin: true
            // only when nothing at all changed (a bare cache-bust hint).
            let is_empty = added.is_empty() && removed.is_empty();
            // B78/V38 — typed LibraryUpdateInfo (all 7 fields no-default in the
            // kotlin SDK; a native LibraryChanged subscriber fails on omission).
            Some(Outbound::new(
                "LibraryChanged",
                serde_json::to_value(LibraryUpdateInfoData {
                    folders_added_to: Vec::new(),
                    folders_removed_from: Vec::new(),
                    items_added: added,
                    items_removed: removed,
                    items_updated: Vec::new(),
                    collection_folders: Vec::new(),
                    is_empty,
                })
                .ok()?,
            ))
        }
        SocketBroadcast::UserDataChanged { user_id, entries } => Some(Outbound::new(
            "UserDataChanged",
            // B36 — each entry is a full serialized UserItemDataDto.
            // jellyfin-web matches cards by `ItemId` (32-hex wire id) /
            // the detail page by `Key`, then applies `Played`,
            // `IsFavorite`, `PlayedPercentage` … in place. A bare
            // `{ItemId}` stub matched nothing and carried no state, so
            // the UI never updated without a manual refresh.
            // B78/V38 — typed wrapper (entries already typed UserItemDataDto).
            serde_json::to_value(UserDataChangeInfo {
                user_id,
                user_data_list: entries,
            })
            .ok()?,
        )),
        SocketBroadcast::SessionCommand {
            session_id,
            controlling_user_id,
            command,
            arg,
        } => translate_session_command(session_id, controlling_user_id, command, arg),
        SocketBroadcast::DeviceCommand {
            device_key,
            controlling_user_id,
            command,
            arg,
        } => {
            let session_id = device_key
                .split_once(':')
                .map_or(device_key.as_str(), |(_, device)| device)
                .to_string();
            translate_session_command(session_id, controlling_user_id, command, arg)
        }
        SocketBroadcast::CastChanged | SocketBroadcast::ScanProgress { .. } => None,
        SocketBroadcast::SessionsChanged => Some(Outbound::new(
            "Sessions",
            serde_json::Value::Array(Vec::new()),
        )),
        // P10 — minimal Sessions payload carrying just the session
        // that changed. jellyfin-web's Currently Watching sidebar +
        // remote-control screens listen for this MessageType and
        // patch the matched session in-place by Id.
        SocketBroadcast::PlaybackProgress {
            session_id,
            user_id,
            item_id,
            item_kind,
            position_ticks,
            is_paused,
        } => {
            // Only stamp a NowPlayingItem when we know its kind: the kotlin
            // BaseItemDto REQUIRES `Type`, so a kind-less item is omitted
            // (nullable field) rather than sent Type-less (which crashes the
            // native Android TV client — B78).
            let now_playing_item = item_kind.map(|k| NowPlayingItemLite {
                id: item_id,
                kind: k.base_item_kind(),
            });
            // kotlin SessionInfoDto / PlayerStateInfo require these non-null
            // fields (B78); real ISO-8601 timestamps, empty lists, valid enum
            // members ("RepeatNone" / "Default").
            let now_iso = pharos_jellyfin_api::dto::format_iso8601(unix_now_ms() / 1000);
            let entry = SessionsBroadcastEntry {
                id: session_id,
                user_id,
                user_name: None,
                device_id: None,
                device_name: None,
                client: None,
                playable_media_types: Vec::new(),
                last_activity_date: now_iso.clone(),
                last_playback_check_in: now_iso,
                is_active: true,
                supports_media_control: false,
                supports_remote_control: true,
                has_custom_device_name: false,
                supported_commands: Vec::new(),
                now_playing_item,
                play_state: SessionPlayStateLite {
                    position_ticks,
                    is_paused,
                    can_seek: true,
                    is_muted: false,
                    repeat_mode: "RepeatNone",
                    playback_order: "Default",
                },
            };
            Some(Outbound::new(
                "Sessions",
                serde_json::to_value([entry]).ok()?,
            ))
        }
        // Library-card scan indicator. `Progress` is a STRING on the wire —
        // jellyfin-web's emby-itemrefreshindicator does `parseFloat(Progress)`
        // and only shows the ring while it is a non-zero numeric string.
        SocketBroadcast::RefreshProgress { item_id, progress } => Some(Outbound::new(
            "RefreshProgress",
            serde_json::to_value(RefreshProgressDto {
                item_id: &item_id,
                progress: format!("{:.1}", progress.clamp(0.0, 100.0)),
            })
            .ok()?,
        )),
        SocketBroadcast::ActivityLogEntry { entry } => Some(Outbound::new(
            "ActivityLogEntry",
            serde_json::Value::Array(vec![entry]),
        )),
    }
}

/// Translate a relayed session command into the correct Jellyfin cast
/// MessageType. B79 — a strict cast target (jellyfin-sdk-kotlin) decodes each
/// message's Data into a typed model whose command/name field is a kotlin
/// ENUM: an out-of-set value fails the whole `kotlinx.serialization` decode and
/// kills the app. So route by the real Jellyfin taxonomy and DROP anything that
/// isn't a valid member rather than emit a poisoned enum:
/// - `Play` → the dedicated `Play` message (`PlayRequest`), never a
///   PlaystateCommand (which has no `Play` member — the original crash).
/// - a valid `PlaystateCommand` → `PlayState`.
/// - a valid `GeneralCommandType` → `GeneralCommand` (with a UUID
///   `ControllingUserId` and a `Map<String,String>` `Arguments`).
/// - anything else → `None` (dropped, logged).
fn translate_session_command(
    session_id: String,
    controlling_user_id: String,
    command: String,
    arg: serde_json::Value,
) -> Option<Outbound> {
    if command == "Play" {
        let play_command = arg
            .get("PlayCommand")
            .and_then(|v| v.as_str())
            .filter(|c| is_play_command(c))
            .unwrap_or("PlayNow")
            .to_string();
        let item_ids = arg.get("ItemIds").and_then(|v| v.as_array()).map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        });
        let start_position_ticks = arg
            .get("StartPositionTicks")
            .and_then(serde_json::Value::as_i64);
        return Some(Outbound::new(
            "Play",
            serde_json::to_value(PlayRequestData {
                item_ids,
                start_position_ticks,
                play_command,
                controlling_user_id,
                session_id,
            })
            .ok()?,
        ));
    }
    if is_playstate_command(&command) {
        // jellyfin-web's playback engine + a native cast target both listen for
        // this MessageType; Command is a valid PlaystateCommand member.
        return Some(Outbound::new(
            "PlayState",
            serde_json::to_value(PlayStateMessageData {
                controlling_user_id,
                session_id,
                command,
                seek_position_ticks: arg
                    .get("SeekPositionTicks")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            })
            .ok()?,
        ));
    }
    if is_general_command(&command) {
        // GeneralCommand family — display, volume, mute, fullscreen, …
        return Some(Outbound::new(
            "GeneralCommand",
            serde_json::to_value(GeneralCommandMessageData {
                controlling_user_id,
                session_id,
                name: command,
                arguments: string_arguments(&arg),
            })
            .ok()?,
        ));
    }
    tracing::warn!(
        command = %command,
        "dropping session command: not a PlaystateCommand / GeneralCommandType / Play (B79)"
    );
    None
}

/// Coerce an arbitrary arg object into a kotlin `Map<String,String>`
/// (`GeneralCommand.Arguments`): each scalar value becomes its string form;
/// null / nested object / array values are dropped (Jellyfin arguments are
/// always string-valued, and a non-string value fails the strict decode).
fn string_arguments(arg: &serde_json::Value) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    if let Some(obj) = arg.as_object() {
        for (k, v) in obj {
            let s = match v {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Number(n) => n.to_string(),
                serde_json::Value::Bool(b) => b.to_string(),
                _ => continue,
            };
            map.insert(k.clone(), serde_json::Value::String(s));
        }
    }
    serde_json::Value::Object(map)
}

/// Exact `PlaystateCommand` enum members (jellyfin-sdk-kotlin). NB: `Play` is
/// NOT here — it is a separate `Play` message (B79).
fn is_playstate_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "Stop"
            | "Pause"
            | "Unpause"
            | "Seek"
            | "NextTrack"
            | "PreviousTrack"
            | "Rewind"
            | "FastForward"
            | "PlayPause"
    )
}

/// Exact `PlayCommand` enum members (the `PlayRequest.PlayCommand` field).
fn is_play_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "PlayNow" | "PlayNext" | "PlayLast" | "PlayInstantMix" | "PlayShuffle"
    )
}

/// Exact `GeneralCommandType` enum members (jellyfin-sdk-kotlin).
fn is_general_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "MoveUp"
            | "MoveDown"
            | "MoveLeft"
            | "MoveRight"
            | "PageUp"
            | "PageDown"
            | "PreviousLetter"
            | "NextLetter"
            | "ToggleOsd"
            | "ToggleContextMenu"
            | "Select"
            | "Back"
            | "TakeScreenshot"
            | "SendKey"
            | "SendString"
            | "GoHome"
            | "GoToSettings"
            | "VolumeUp"
            | "VolumeDown"
            | "Mute"
            | "Unmute"
            | "ToggleMute"
            | "SetVolume"
            | "SetAudioStreamIndex"
            | "SetSubtitleStreamIndex"
            | "ToggleFullscreen"
            | "DisplayContent"
            | "GoToSearch"
            | "DisplayMessage"
            | "SetRepeatMode"
            | "ChannelUp"
            | "ChannelDown"
            | "Guide"
            | "ToggleStats"
            | "PlayMediaSource"
            | "PlayTrailers"
            | "SetShuffleQueue"
            | "PlayState"
            | "PlayNext"
            | "ToggleOsdMenu"
            | "Play"
            | "SetMaxStreamingBitrate"
            | "SetPlaybackOrder"
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// V581: `GroupJoined`'s `GroupInfoDto` carries the group's real name and
    /// play state, not the `SyncPlay` / `Idle` placeholders.
    #[test]
    fn group_joined_carries_real_name_and_state() {
        use pharos_sync::messages::{GroupId, GroupPlayState, MemberId, MemberSummary};
        let ctx = TranslateCtx {
            group_id: None,
            epoch_unix_ms: 0,
            current_pli: None,
        };
        let m = MemberId::new();
        let out = translate_outbound(
            ServerMsg::Joined {
                group_id: GroupId::new(),
                leader: m,
                members: vec![MemberSummary {
                    member_id: m,
                    name: "lace".into(),
                    is_leader: true,
                    device: None,
                }],
                group_name: "Movie Night".into(),
                state: GroupPlayState::Paused,
            },
            &ctx,
        )
        .unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&out).unwrap()).unwrap();
        assert_eq!(v["Data"]["Type"], "GroupJoined");
        assert_eq!(v["Data"]["Data"]["GroupName"], "Movie Night");
        assert_eq!(v["Data"]["Data"]["State"], "Paused");
        assert_eq!(v["Data"]["Data"]["Participants"][0], "lace");
        assert!(v["Data"]["Data"]["LastUpdatedAt"].is_string());
    }

    /// V582: the wire shape of Jellyfin's `SyncPlayGroupDoesNotExistUpdate`.
    #[test]
    fn group_does_not_exist_matches_jellyfin_wire_shape() {
        let ctx = TranslateCtx {
            group_id: None,
            epoch_unix_ms: 0,
            current_pli: None,
        };
        let out = translate_outbound(ServerMsg::GroupDoesNotExist, &ctx).unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&out).unwrap()).unwrap();
        assert_eq!(v["MessageType"], "SyncPlayGroupUpdate");
        assert_eq!(v["Data"]["Type"], "GroupDoesNotExist");
        assert_eq!(v["Data"]["GroupId"], "00000000-0000-0000-0000-000000000000");
        assert_eq!(v["Data"]["Data"], "");
    }

    #[test]
    fn translate_pause_carries_position_ticks() {
        // jellyfin-web's schedulePause seeks to the command's PositionTicks;
        // a Pause without one seeks the client to 0:00.
        let ctx = TranslateCtx {
            group_id: None,
            epoch_unix_ms: 0,
            current_pli: Some("pli-1"),
        };
        let out = translate_outbound(
            ServerMsg::Pause {
                by: None,
                at_server_ms: 1_000,
                position_ms: 654_321,
            },
            &ctx,
        )
        .unwrap();
        assert_eq!(out.message_type, "SyncPlayCommand");
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&out).unwrap()).unwrap();
        assert_eq!(v["Data"]["Command"], "Pause");
        assert_eq!(v["Data"]["PositionTicks"], 654_321u64 * 10_000);
    }

    /// V396, V395: a Jellyfin member is told nothing about group tracks, and a
    /// pause that names a member translates exactly as one that names none.
    #[test]
    fn jellyfin_hears_nothing_of_tracks_and_ignores_who_paused() {
        use pharos_sync::messages::{GroupTracks, MemberId, TrackChoice};
        let ctx = TranslateCtx {
            group_id: None,
            epoch_unix_ms: 0,
            current_pli: Some("pli-1"),
        };
        let tracks = GroupTracks {
            audio: TrackChoice::Index(1),
            subtitle: TrackChoice::Off,
            by: Some(MemberId::new()),
        };
        assert!(translate_outbound(ServerMsg::Tracks { tracks }, &ctx).is_none());
        assert!(translate_outbound(
            ServerMsg::MemberTracks {
                member_id: MemberId::new(),
                own_tracks: true,
            },
            &ctx
        )
        .is_none());
        assert!(translate_outbound(
            ServerMsg::NextHeld {
                playlist_item_id: "pli-1".into(),
                by: MemberId::new(),
            },
            &ctx
        )
        .is_none());
        let pause = |by| {
            let out = translate_outbound(
                ServerMsg::Pause {
                    by,
                    at_server_ms: 1_000,
                    position_ms: 5,
                },
                &ctx,
            )
            .unwrap();
            // The id and the emit time are per message.
            let mut data = serde_json::to_value(&out).unwrap()["Data"].take();
            data.as_object_mut().unwrap().remove("EmittedAt");
            data
        };
        assert_eq!(pause(Some(MemberId::new())), pause(None));
    }

    #[test]
    fn translate_queue_edits_use_jellyfins_play_queue_update_reasons() {
        // jellyfin-web's QueueCore switches on `Reason`; an unmapped engine
        // reason falls back to NewPlaylist, which reloads the player.
        let ctx = TranslateCtx {
            group_id: None,
            epoch_unix_ms: 0,
            current_pli: None,
        };
        for (engine, wire) in [
            ("queue", "Queue"),
            ("queue_next", "QueueNext"),
            ("remove_items", "RemoveItems"),
            ("move_item", "MoveItem"),
        ] {
            let out = translate_outbound(
                ServerMsg::PlayQueue {
                    reason: engine.into(),
                    items: Vec::new(),
                    playing_index: 0,
                    start_position_ms: 0,
                    is_playing: false,
                    repeat_mode: "RepeatNone".into(),
                    shuffle_mode: "Sorted".into(),
                    last_update_unix_ms: 1,
                },
                &ctx,
            )
            .unwrap();
            let v: serde_json::Value =
                serde_json::from_str(&serde_json::to_string(&out).unwrap()).unwrap();
            assert_eq!(v["Data"]["Type"], "PlayQueue");
            assert_eq!(v["Data"]["Data"]["Reason"], wire, "engine reason {engine}");
        }
    }

    #[test]
    fn translate_library_changed_emits_libchanged_outbound() {
        let out = translate_broadcast(SocketBroadcast::LibraryChanged {
            added: Vec::new(),
            removed: Vec::new(),
        })
        .unwrap();
        assert_eq!(out.message_type, "LibraryChanged");
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&out).unwrap()).unwrap();
        assert_eq!(v["MessageType"], "LibraryChanged");
        // B78/V38 — kotlin LibraryUpdateInfo has NO defaulted fields: all seven
        // must be present or a native LibraryChanged subscriber fails the frame.
        for f in [
            "FoldersAddedTo",
            "FoldersRemovedFrom",
            "ItemsAdded",
            "ItemsRemoved",
            "ItemsUpdated",
            "CollectionFolders",
        ] {
            assert!(v["Data"][f].is_array(), "{f} must be a present array");
        }
        // A bare hint (no deltas) reports IsEmpty = true.
        assert_eq!(v["Data"]["IsEmpty"], true);
    }

    #[test]
    fn translate_refresh_progress_emits_string_percent() {
        // jellyfin-web's emby-itemrefreshindicator does parseFloat(Data.Progress)
        // — Progress MUST be a string, and ItemId must match the card's data-id.
        let out = translate_broadcast(SocketBroadcast::RefreshProgress {
            item_id: "abc123".into(),
            progress: 42.47,
        })
        .unwrap();
        assert_eq!(out.message_type, "RefreshProgress");
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&out).unwrap()).unwrap();
        assert_eq!(v["MessageType"], "RefreshProgress");
        assert_eq!(v["Data"]["ItemId"], "abc123");
        // String, not number; one decimal place.
        assert_eq!(v["Data"]["Progress"], "42.5");
        assert!(v["Data"]["Progress"].is_string(), "Progress is a string");
    }

    #[test]
    fn refresh_progress_clamps_out_of_range() {
        let over = translate_broadcast(SocketBroadcast::RefreshProgress {
            item_id: "x".into(),
            progress: 150.0,
        })
        .unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&over).unwrap()).unwrap();
        assert_eq!(v["Data"]["Progress"], "100.0");
    }

    #[test]
    fn refresh_progress_dto_serializes_to_the_former_literal() {
        // Pins the typed RefreshProgressDto to the bytes the old json! literal
        // produced, for an in-range and a clamped percent.
        for progress in [42.47_f64, 150.0] {
            let formatted = format!("{:.1}", progress.clamp(0.0, 100.0));
            let dto = RefreshProgressDto {
                item_id: "abc123",
                progress: formatted.clone(),
            };
            let old = serde_json::json!({
                "ItemId": "abc123",
                "Progress": formatted,
            });
            assert_eq!(
                serde_json::to_string(&dto).unwrap(),
                serde_json::to_string(&old).unwrap(),
            );
        }
    }

    #[test]
    fn tasks_info_interval_parses_jellyfin_shape() {
        // Jellyfin sends Data = "<startDelayMs>,<intervalMs>".
        assert_eq!(
            parse_tasks_info_interval(&serde_json::json!("1000,1000")),
            1000
        );
        assert_eq!(
            parse_tasks_info_interval(&serde_json::json!("0,2500")),
            2500
        );
        // Floored at 500 so a client can't make the ticker spin.
        assert_eq!(parse_tasks_info_interval(&serde_json::json!("0,10")), 500);
        // Missing / malformed → default 1000.
        assert_eq!(parse_tasks_info_interval(&serde_json::json!(null)), 1000);
        assert_eq!(
            parse_tasks_info_interval(&serde_json::json!("garbage")),
            1000
        );
    }

    #[test]
    fn translate_library_changed_carries_scan_deltas() {
        // LIB-A4 — a scan's added/removed ids land in the wire arrays
        // jellyfin-web reads to refresh surgically.
        let out = translate_broadcast(SocketBroadcast::LibraryChanged {
            added: vec!["10".into(), "20".into()],
            removed: vec!["30".into()],
        })
        .unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&out).unwrap()).unwrap();
        assert_eq!(v["Data"]["ItemsAdded"], serde_json::json!(["10", "20"]));
        assert_eq!(v["Data"]["ItemsRemoved"], serde_json::json!(["30"]));
        assert_eq!(v["Data"]["IsEmpty"], false);
    }

    #[test]
    fn translate_member_left_carries_username_not_uuid() {
        // B37 — jellyfin-web renders the UserLeft payload verbatim in its
        // "left the group" toast; real Jellyfin sends the USERNAME.
        let member_id = pharos_sync::MemberId::new();
        let ctx = TranslateCtx {
            group_id: Some(pharos_sync::GroupId::new()),
            epoch_unix_ms: 0,
            current_pli: None,
        };
        let out = translate_outbound(
            ServerMsg::MemberLeft {
                member_id,
                name: "jana".into(),
            },
            &ctx,
        )
        .unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&out).unwrap()).unwrap();
        assert_eq!(v["Data"]["Type"], "UserLeft");
        assert_eq!(v["Data"]["Data"], "jana");
    }

    #[test]
    fn translate_userdata_changed_carries_full_dto_entries() {
        // B36 — the wire UserDataList must carry the serialized
        // UserItemDataDto verbatim (ItemId, Key, Played, …), not a bare
        // {ItemId} stub: jellyfin-web patches cards by ItemId/Key and
        // reads the state fields off each entry.
        let entry = serde_json::json!({
            "ItemId": "0000000000000000000000000000002a",
            "Key": "42",
            "Played": true,
            "IsFavorite": false,
            "PlayCount": 1,
            "PlaybackPositionTicks": 0,
            "PlayedPercentage": 0.0,
        });
        let out = translate_broadcast(SocketBroadcast::UserDataChanged {
            user_id: "u-1".into(),
            entries: vec![entry.clone()],
        })
        .unwrap();
        assert_eq!(out.message_type, "UserDataChanged");
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&out).unwrap()).unwrap();
        assert_eq!(v["Data"]["UserId"], "u-1");
        assert_eq!(v["Data"]["UserDataList"][0], entry);
    }

    #[test]
    fn translate_playback_progress_emits_sessions_outbound() {
        let out = translate_broadcast(SocketBroadcast::PlaybackProgress {
            session_id: "s-1".into(),
            user_id: "u-1".into(),
            item_id: "42".into(),
            item_kind: Some(pharos_core::MediaKind::Episode),
            position_ticks: 12_345_000,
            is_paused: true,
        })
        .unwrap();
        assert_eq!(out.message_type, "Sessions");
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&out).unwrap()).unwrap();
        assert_eq!(v["Data"][0]["Id"], "s-1");
        assert_eq!(v["Data"][0]["UserId"], "u-1");
        assert_eq!(v["Data"][0]["NowPlayingItem"]["Id"], "42");
        // B78 — the kotlin BaseItemDto REQUIRES `Type`; a Type-less
        // NowPlayingItem crashes the native Android TV client.
        assert_eq!(v["Data"][0]["NowPlayingItem"]["Type"], "Episode");
        assert_eq!(v["Data"][0]["PlayState"]["PositionTicks"], 12_345_000);
        assert_eq!(v["Data"][0]["PlayState"]["IsPaused"], true);
        // B78 — kotlin PlayerStateInfo + SessionInfoDto require these non-null
        // fields; a native client crashes on any missing one. Enums must be
        // valid members.
        assert_eq!(v["Data"][0]["PlayState"]["CanSeek"], true);
        assert_eq!(v["Data"][0]["PlayState"]["IsMuted"], false);
        assert_eq!(v["Data"][0]["PlayState"]["RepeatMode"], "RepeatNone");
        assert_eq!(v["Data"][0]["PlayState"]["PlaybackOrder"], "Default");
        assert_eq!(v["Data"][0]["IsActive"], true);
        assert!(v["Data"][0]["LastActivityDate"].is_string());
        assert!(v["Data"][0]["PlayableMediaTypes"].is_array());
        assert!(v["Data"][0]["SupportedCommands"].is_array());
        assert!(v["Data"][0]["HasCustomDeviceName"].is_boolean());
    }

    #[test]
    fn translate_playback_progress_omits_now_playing_item_when_kind_unknown() {
        // B78 — an unresolved kind must NOT emit a `Type`-less NowPlayingItem
        // (that crashes strict clients); the nullable field is omitted instead.
        let out = translate_broadcast(SocketBroadcast::PlaybackProgress {
            session_id: "s-1".into(),
            user_id: "u-1".into(),
            item_id: "42".into(),
            item_kind: None,
            position_ticks: 1,
            is_paused: false,
        })
        .unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&out).unwrap()).unwrap();
        assert!(v["Data"][0]["NowPlayingItem"].is_null());
    }

    #[test]
    fn a_device_command_is_a_playstate_message_that_only_its_device_accepts() {
        let b = SocketBroadcast::DeviceCommand {
            device_key: "u1:dev-a".into(),
            controlling_user_id: "u1".into(),
            command: "Stop".into(),
            arg: serde_json::json!({}),
        };
        assert!(!is_for_another_device(&b, "u1:dev-a"));
        assert!(is_for_another_device(&b, "u1:dev-b"));
        assert!(is_for_another_device(&b, "u2:dev-a"));
        let out = translate_broadcast(b).unwrap();
        assert_eq!(out.message_type, "PlayState");
        assert_eq!(out.data["Command"], "Stop");
        assert_eq!(out.data["SessionId"], "dev-a");
        assert!(!is_for_another_device(
            &SocketBroadcast::SessionsChanged,
            "u1:dev-a"
        ));
    }

    #[test]
    fn sessions_changed_is_an_empty_sessions_patch_and_cast_changed_is_internal() {
        let out = translate_broadcast(SocketBroadcast::SessionsChanged).unwrap();
        assert_eq!(out.message_type, "Sessions");
        assert_eq!(out.data, serde_json::json!([]));
        assert!(translate_broadcast(SocketBroadcast::CastChanged).is_none());
    }

    #[test]
    fn translate_session_command_emits_playstate_outbound() {
        let out = translate_broadcast(SocketBroadcast::SessionCommand {
            session_id: "s-1".into(),
            controlling_user_id: "abc123".into(),
            command: "Pause".into(),
            arg: serde_json::json!({}),
        })
        .unwrap();
        assert_eq!(out.message_type, "PlayState");
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&out).unwrap()).unwrap();
        assert_eq!(v["Data"]["SessionId"], "s-1");
        assert_eq!(v["Data"]["Command"], "Pause");
        // The issuing user rides through as ControllingUserId.
        assert_eq!(v["Data"]["ControllingUserId"], "abc123");
    }

    #[test]
    fn translate_session_command_passes_seek_position_ticks_through() {
        let out = translate_broadcast(SocketBroadcast::SessionCommand {
            session_id: "s-1".into(),
            controlling_user_id: "abc123".into(),
            command: "Seek".into(),
            arg: serde_json::json!({ "SeekPositionTicks": 9876543 }),
        })
        .unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&out).unwrap()).unwrap();
        assert_eq!(v["Data"]["SeekPositionTicks"], 9876543);
    }

    #[test]
    fn translate_session_command_routes_general_commands_as_general_command() {
        let out = translate_broadcast(SocketBroadcast::SessionCommand {
            session_id: "s-1".into(),
            controlling_user_id: "abc123".into(),
            command: "SetVolume".into(),
            arg: serde_json::json!({ "Volume": 60 }),
        })
        .unwrap();
        assert_eq!(out.message_type, "GeneralCommand");
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&out).unwrap()).unwrap();
        assert_eq!(v["Data"]["Name"], "SetVolume");
        assert_eq!(v["Data"]["ControllingUserId"], "abc123");
        // B79 — Arguments is a Map<String,String>: the numeric Volume is
        // coerced to a string so the kotlin decode doesn't fail.
        assert_eq!(v["Data"]["Arguments"]["Volume"], "60");
    }

    #[test]
    fn translate_session_command_togglemute_is_general_not_playstate() {
        let out = translate_broadcast(SocketBroadcast::SessionCommand {
            session_id: "s-2".into(),
            controlling_user_id: "abc123".into(),
            command: "ToggleMute".into(),
            arg: serde_json::json!({}),
        })
        .unwrap();
        assert_eq!(out.message_type, "GeneralCommand");
    }

    #[test]
    fn translate_session_command_play_is_its_own_message_not_playstate() {
        // B79 — "Play" is NOT a PlaystateCommand member; it must go out as the
        // dedicated Play (PlayRequest) message with a valid PlayCommand + a
        // ControllingUserId, or a native cast target crashes decoding the enum.
        let out = translate_broadcast(SocketBroadcast::SessionCommand {
            session_id: "s-9".into(),
            controlling_user_id: "user-uuid".into(),
            command: "Play".into(),
            arg: serde_json::json!({
                "ItemIds": ["aa", "bb"],
                "StartPositionTicks": 500,
                "PlayCommand": "PlayNow",
            }),
        })
        .unwrap();
        assert_eq!(out.message_type, "Play");
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&out).unwrap()).unwrap();
        assert_eq!(v["Data"]["PlayCommand"], "PlayNow");
        assert_eq!(v["Data"]["ControllingUserId"], "user-uuid");
        assert_eq!(v["Data"]["ItemIds"][0], "aa");
        assert_eq!(v["Data"]["StartPositionTicks"], 500);
    }

    #[test]
    fn translate_session_command_play_defaults_invalid_playcommand_to_playnow() {
        let out = translate_broadcast(SocketBroadcast::SessionCommand {
            session_id: "s-9".into(),
            controlling_user_id: "u".into(),
            command: "Play".into(),
            arg: serde_json::json!({ "PlayCommand": "Bogus" }),
        })
        .unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&out).unwrap()).unwrap();
        // A non-member PlayCommand is replaced, never forwarded (B79).
        assert_eq!(v["Data"]["PlayCommand"], "PlayNow");
    }

    #[test]
    fn translate_session_command_unknown_command_is_dropped_not_poisoned() {
        // B79 — an arbitrary command is neither a PlaystateCommand nor a
        // GeneralCommandType member, so it must be DROPPED, not emitted as an
        // invalid enum that fails the whole kotlinx decode.
        let out = translate_broadcast(SocketBroadcast::SessionCommand {
            session_id: "s-1".into(),
            controlling_user_id: "u".into(),
            command: "TotallyMadeUp".into(),
            arg: serde_json::json!({}),
        });
        assert!(out.is_none());
    }

    #[test]
    fn socket_close_cause_labels_are_distinct() {
        // Every variant exhaustively, so a new cause added later without a
        // label stays caught here (and the dashboard breakdown can't silently
        // start double-counting two causes under one string).
        let all = [
            SocketCloseCause::Drain,
            SocketCloseCause::IdleTimeout,
            SocketCloseCause::SendFailed,
            SocketCloseCause::StreamEnd,
            SocketCloseCause::PeerClose {
                code: Some(1000),
                description: None,
            },
            SocketCloseCause::ReadError("boom".into()),
        ];
        let labels: Vec<&str> = all.iter().map(SocketCloseCause::label).collect();
        let mut sorted = labels.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(
            sorted.len(),
            labels.len(),
            "duplicate cause label: {labels:?}"
        );
        assert_eq!(
            labels,
            vec![
                "drain",
                "idle_timeout",
                "send_failed",
                "stream_end",
                "peer_close",
                "read_error",
            ],
            "cause labels must stay stable — a rename breaks the LogQL/PromQL \
             dashboard contract"
        );
    }

    /// B265 / V201: a `SyncPlayJoinGroup` frame admits only a user who may see
    /// the group's queue; a refused frame answers NotInGroup and joins nothing.
    /// Disarm check: with the frame's `may_join` gate removed, the restricted
    /// user joins.
    #[actix_web::test]
    async fn a_socket_join_frame_needs_a_visible_queue() {
        let stores = crate::state::Stores::connect("sqlite::memory:")
            .await
            .unwrap();
        let state = AppState::new(stores, "t".into());
        let registry = GroupRegistry::spawn(std::sync::Arc::new(pharos_sync::LocalDelivery::new(
            MemberSinks::new(),
        )));
        let group = registry.create().await.unwrap();
        let leader = MemberId::new();
        let (reply, joined) = oneshot::channel();
        group
            .tx
            .send(GroupMsg::AddMember {
                user: None,
                member_id: leader,
                name: "leader".into(),
                reply,
            })
            .await
            .unwrap();
        joined.await.unwrap();
        group
            .tx
            .send(GroupMsg::SetNewQueue {
                sender: leader,
                item_ids: vec![format!("{:032x}", 4242)],
                item_runtimes_ms: vec![None],
                playing_index: 0,
                start_position_ms: 0,
            })
            .await
            .unwrap();
        assert!(!group.snapshot().await.unwrap().queue_item_ids.is_empty());

        let mut user = pharos_core::User {
            id: pharos_core::UserId::new(),
            name: "restricted".into(),
            policy: pharos_core::UserPolicy {
                enable_all_folders: false,
                ..pharos_core::UserPolicy::default()
            },
            has_password: true,
        };
        let mut outcomes = Vec::new();
        for all_folders in [false, true] {
            user.policy.enable_all_folders = all_folders;
            let frame: Inbound = serde_json::from_value(serde_json::json!({
                "MessageType": "SyncPlayJoinGroup",
                "Data": { "GroupId": group.group_id.0 },
            }))
            .unwrap();
            let (out, mut out_rx) = mpsc::channel(4);
            let mut current = None;
            handle_inbound(
                frame,
                &mut current,
                MemberId::new(),
                "member",
                &registry,
                Instant::now(),
                JoinGate {
                    state: &state,
                    user: &user,
                    out: &out,
                },
            )
            .await;
            let not_in_group = matches!(out_rx.try_recv(), Ok(ServerMsg::NotInGroup));
            outcomes.push((all_folders, current.is_some(), not_in_group));
        }
        assert_eq!(outcomes, vec![(false, false, true), (true, true, false)]);
    }

    /// B266: a `SyncPlayCreateGroup` frame creates a group only for a user
    /// whose `SyncPlayAccess` is `CreateAndJoinGroups` (or empty, Jellyfin's
    /// default); a refused frame
    /// answers NotInGroup and joins nothing.
    /// Disarm check: with the frame's `sync_play_allows` gate removed, the
    /// `JoinGroups` user creates a group.
    #[actix_web::test]
    async fn a_socket_create_frame_needs_create_access() {
        let stores = crate::state::Stores::connect("sqlite::memory:")
            .await
            .unwrap();
        let state = AppState::new(stores, "t".into());
        let registry = GroupRegistry::spawn(std::sync::Arc::new(pharos_sync::LocalDelivery::new(
            MemberSinks::new(),
        )));
        let mut user = pharos_core::User {
            id: pharos_core::UserId::new(),
            name: "member".into(),
            policy: pharos_core::UserPolicy::default(),
            has_password: true,
        };
        let mut outcomes = Vec::new();
        for access in ["None", "JoinGroups", "CreateAndJoinGroups", ""] {
            user.policy.sync_play_access = access.into();
            let frame: Inbound = serde_json::from_value(serde_json::json!({
                "MessageType": "SyncPlayCreateGroup",
                "Data": {},
            }))
            .unwrap();
            let (out, mut out_rx) = mpsc::channel(4);
            let mut current = None;
            handle_inbound(
                frame,
                &mut current,
                MemberId::new(),
                "member",
                &registry,
                Instant::now(),
                JoinGate {
                    state: &state,
                    user: &user,
                    out: &out,
                },
            )
            .await;
            let not_in_group = matches!(out_rx.try_recv(), Ok(ServerMsg::NotInGroup));
            outcomes.push((access, current.is_some(), not_in_group));
        }
        assert_eq!(
            outcomes,
            vec![
                ("None", false, true),
                ("JoinGroups", false, true),
                ("CreateAndJoinGroups", true, false),
                ("", true, false),
            ]
        );
    }

    #[actix_web::test]
    async fn record_socket_closed_increments_counter_for_cause() {
        let _ = crate::obs::init("info", None);
        record_socket_closed(&SocketCloseCause::IdleTimeout);
        let body = crate::obs::render();
        assert!(
            body.contains("pharos_syncplay_socket_closed_total"),
            "missing counter; rendered:\n{body}"
        );
        assert!(
            body.contains("cause=\"idle_timeout\""),
            "missing cause label; rendered:\n{body}"
        );
    }
}
