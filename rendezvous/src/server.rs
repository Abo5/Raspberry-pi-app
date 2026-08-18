//! HTTP + WebSocket surface (planning/06-RENDEZVOUS.md §4).
//!
//! `GET  /healthz`            liveness
//! `GET  /metrics`            counts only — connections, pairs, relayed bytes
//! `GET  /ws`                 signalling + relay (the only interesting one)
//! `POST /register-push`      { rendezvousId, apnsToken, wakeSecret } → 204
//! `POST /wake`               { rendezvousId, wakeSecret }            → 204
//! `POST /forget`             { rendezvousId, wakeSecret }            → 204
//!
//! Nothing here logs a payload. Log lines carry a *truncated* rendezvous id so an
//! operator can correlate a support report without the log becoming a second copy
//! of the routing table.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::mpsc;

use crate::broker::{Broker, Egress, Inbound, Outbound, Role, RouteError};
use crate::push::Pusher;
use crate::store::Store;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Clone)]
pub struct AppState {
    pub broker: Broker,
    pub store: Store,
    pub pusher: Arc<dyn Pusher>,
    pub started_at: i64,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/metrics", get(metrics))
        .route("/ws", get(ws_handler))
        .route("/register-push", post(register_push))
        .route("/wake", post(wake))
        .route("/forget", post(forget))
        .with_state(state)
}

/// Enough of an id to correlate a report, too little to enumerate.
fn short(id: &str) -> String {
    id.chars().take(8).collect()
}

async fn healthz() -> impl IntoResponse {
    Json(json!({ "ok": true, "version": env!("CARGO_PKG_VERSION") }))
}

async fn metrics(State(s): State<AppState>) -> Response {
    // Counters only. There is deliberately no per-pair breakdown: that would be a
    // live copy of who is talking to whom.
    Json(json!({
        "uptimeS": (now_ms() - s.started_at) / 1000,
        "livePairs": s.broker.live_pairs(),
        "liveConnections": s.broker.live_connections(),
        "relayedBytes": s.broker.relayed_bytes(),
        "pushRegistrations": s.store.count().unwrap_or(-1),
        "pushesSent": s.pusher.sent_count(),
    }))
    .into_response()
}

// ------------------------------------------------------------------ push API

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegisterPushBody {
    rendezvous_id: String,
    apns_token: String,
    /// The per-pair secret that will authenticate `/wake`. Established at
    /// pairing; never an E2EE key.
    wake_secret: String,
}

async fn register_push(State(s): State<AppState>, Json(b): Json<RegisterPushBody>) -> Response {
    if b.rendezvous_id.trim().is_empty()
        || b.apns_token.trim().is_empty()
        || b.wake_secret.len() < 16
    {
        return (
            StatusCode::BAD_REQUEST,
            "rendezvousId and apnsToken are required; wakeSecret must be at least 16 characters",
        )
            .into_response();
    }
    match s
        .store
        .register_push(&b.rendezvous_id, &b.apns_token, &b.wake_secret, now_ms())
    {
        Ok(()) => {
            tracing::info!(pair = %short(&b.rendezvous_id), "push registration stored");
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => {
            tracing::error!("store error: {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, "store error").into_response()
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WakeBody {
    rendezvous_id: String,
    wake_secret: String,
}

/// Send the **empty** wake push. There is no field here for content, by design:
/// the client composes the alert text locally from data it fetches over the E2EE
/// session (planning/09-SECURITY.md, P1).
async fn wake(State(s): State<AppState>, Json(b): Json<WakeBody>) -> Response {
    match s.store.wake_authorised(&b.rendezvous_id, &b.wake_secret) {
        Ok(true) => {}
        Ok(false) => {
            // Same answer whether the pair is unknown or the secret is wrong, so
            // /wake can't be used to enumerate rendezvous ids.
            tracing::warn!(pair = %short(&b.rendezvous_id), "wake refused");
            return (StatusCode::FORBIDDEN, "not authorised to wake this pair").into_response();
        }
        Err(e) => {
            tracing::error!("store error: {e:#}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "store error").into_response();
        }
    }
    match s.pusher.wake(&b.rendezvous_id).await {
        Ok(()) => {
            tracing::info!(pair = %short(&b.rendezvous_id), "wake push sent");
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => {
            tracing::warn!(pair = %short(&b.rendezvous_id), "wake push failed: {e}");
            (StatusCode::BAD_GATEWAY, format!("push failed: {e}")).into_response()
        }
    }
}

/// Erase a pair. Unpairing on the phone must be able to remove the row.
async fn forget(State(s): State<AppState>, Json(b): Json<WakeBody>) -> Response {
    match s.store.wake_authorised(&b.rendezvous_id, &b.wake_secret) {
        Ok(true) => {}
        Ok(false) => return (StatusCode::FORBIDDEN, "not authorised").into_response(),
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "store error").into_response(),
    }
    match s.store.forget(&b.rendezvous_id) {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "store error").into_response(),
    }
}

// ------------------------------------------------------------------ the socket

async fn ws_handler(State(s): State<AppState>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| serve_socket(socket, s))
}

async fn serve_socket(socket: WebSocket, state: AppState) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Egress>();

    // One task owns the write half, so control and relay frames can't interleave.
    let writer = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            let out = match msg {
                Egress::Control(c) => match serde_json::to_string(&c) {
                    Ok(txt) => Message::Text(txt),
                    Err(_) => continue,
                },
                Egress::Frame(bytes) => Message::Binary(bytes),
                Egress::Close => break,
            };
            if sink.send(out).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });

    // Identity is established by the first `register`; nothing else is accepted
    // until then.
    let mut identity: Option<(String, Role)> = None;

    while let Some(Ok(msg)) = stream.next().await {
        match msg {
            Message::Text(txt) => {
                let parsed: Result<Inbound, _> = serde_json::from_str(&txt);
                let Ok(inbound) = parsed else {
                    let _ = tx.send(Egress::Control(Outbound::Error {
                        code: "E-0301",
                        message: "unrecognised message".into(),
                    }));
                    continue;
                };
                if !handle_control(&state, &tx, &mut identity, inbound).await {
                    break;
                }
            }
            Message::Binary(frame) => {
                let Some((id, role)) = identity.clone() else {
                    let _ = tx.send(Egress::Control(Outbound::Error {
                        code: RouteError::NotRegistered.code(),
                        message: RouteError::NotRegistered.message(),
                    }));
                    continue;
                };
                // The one place bytes cross the service. They are moved, counted,
                // and never examined.
                if let Err(e) = state.broker.relay(&id, role, frame) {
                    let _ = tx.send(Egress::Control(Outbound::Error {
                        code: e.code(),
                        message: e.message(),
                    }));
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    if let Some((id, role)) = identity {
        state.broker.unregister(&id, role);
        tracing::info!(pair = %short(&id), role = role.as_str(), "disconnected");
    }
    let _ = tx.send(Egress::Close);
    let _ = writer.await;
}

/// Returns false when the connection should end.
async fn handle_control(
    state: &AppState,
    tx: &mpsc::UnboundedSender<Egress>,
    identity: &mut Option<(String, Role)>,
    inbound: Inbound,
) -> bool {
    // Every message except `register` needs an established identity.
    macro_rules! ident {
        () => {
            match identity.clone() {
                Some(v) => v,
                None => {
                    let _ = tx.send(Egress::Control(Outbound::Error {
                        code: RouteError::NotRegistered.code(),
                        message: RouteError::NotRegistered.message(),
                    }));
                    return true;
                }
            }
        };
    }

    macro_rules! route {
        ($id:expr, $role:expr, $msg:expr) => {
            if let Err(e) = state.broker.route_control(&$id, $role, $msg) {
                let _ = tx.send(Egress::Control(Outbound::Error {
                    code: e.code(),
                    message: e.message(),
                }));
            }
        };
    }

    match inbound {
        Inbound::Register {
            role,
            rendezvous_id,
        } => {
            if rendezvous_id.len() < 8 || rendezvous_id.len() > 128 {
                let _ = tx.send(Egress::Control(Outbound::Error {
                    code: "E-0506",
                    message: "rendezvous_id must be 8–128 characters".into(),
                }));
                return true;
            }
            if identity.is_some() {
                let _ = tx.send(Egress::Control(Outbound::Error {
                    code: "E-0507",
                    message: "this connection is already registered".into(),
                }));
                return true;
            }
            match state.broker.register(&rendezvous_id, role, tx.clone()) {
                Ok(peer_present) => {
                    // The pair is touched so housekeeping can age it out; nothing
                    // about the session itself is written.
                    if let Err(e) = state.store.touch(&rendezvous_id, now_ms()) {
                        tracing::error!("store error: {e:#}");
                    }
                    *identity = Some((rendezvous_id.clone(), role));
                    tracing::info!(
                        pair = %short(&rendezvous_id),
                        role = role.as_str(),
                        peer_present,
                        "registered"
                    );
                    let _ = tx.send(Egress::Control(Outbound::Registered {
                        ok: true,
                        peer_present,
                    }));
                }
                Err(e) => {
                    let _ = tx.send(Egress::Control(Outbound::Error {
                        code: e.code(),
                        message: e.message(),
                    }));
                    return false;
                }
            }
        }
        Inbound::Offer { sdp } => {
            let (id, role) = ident!();
            route!(id, role, Outbound::Offer { sdp });
        }
        Inbound::Answer { sdp } => {
            let (id, role) = ident!();
            route!(id, role, Outbound::Answer { sdp });
        }
        Inbound::Ice { candidate } => {
            let (id, role) = ident!();
            route!(id, role, Outbound::Ice { candidate });
        }
        Inbound::RelayRequest => {
            let (id, role) = ident!();
            if let Err(e) = state.broker.request_relay(&id, role) {
                let _ = tx.send(Egress::Control(Outbound::Error {
                    code: e.code(),
                    message: e.message(),
                }));
            }
        }
        Inbound::Bye => return false,
    }
    true
}

/// Drop pairs nobody has touched for a long time.
pub fn spawn_pruner(store: Store, max_age_days: i64) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            let cutoff = now_ms() - max_age_days * 86_400_000;
            match store.prune(cutoff) {
                Ok(n) if n > 0 => tracing::info!("pruned {n} stale pair row(s)"),
                Ok(_) => {}
                Err(e) => tracing::error!("prune failed: {e:#}"),
            }
        }
    });
}
