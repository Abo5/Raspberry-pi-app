//! The local HTTP + WebSocket API (planning/07-PROTOCOL-API.md §1).
//!
//! Phase 2 makes every route real: `/series` answers from the SQLite store with
//! the tier and coverage it used, `/actions` comes from the allow-list and
//! actually runs, and rules/alerts are owned by the Pi.
//!
//! NOTE: still plain HTTP on the LAN with a bearer token. Phase 3 replaces this
//! with the Noise session over Rendezvous; that's the documented boundary, not
//! an oversight.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path, Query, State,
    },
    http::{header, Request, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{broadcast, Mutex, RwLock};

use crate::actions;
use crate::config::Config;
use crate::identity::Identity;
use crate::rules::{self, Engine};
use crate::shell;
use crate::store::{now_ms, ActionRun, Retention, Rule, Store};

#[derive(Clone)]
pub struct AppState {
    /// Swapped wholesale on hot reload, so a handler always sees one consistent config.
    pub cfg: Arc<RwLock<Arc<Config>>>,
    pub store: Store,
    pub live: broadcast::Sender<String>, // JSON snapshots fanned out to WS subscribers
    /// One action at a time: the UI shows a single "running" state, and two
    /// concurrent `apt` runs would fight over the dpkg lock anyway.
    pub running_action: Arc<Mutex<Option<String>>>,
    /// Live PTYs, which survive a transport drop so the client can reattach.
    pub shells: shell::Registry,
    /// The Agent's long-term keypair and trusted-device set.
    pub identity: Arc<Identity>,
    pub started_at: i64,
}

impl AppState {
    pub async fn cfg(&self) -> Arc<Config> {
        self.cfg.read().await.clone()
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/agent", get(agent_facts))
        .route("/snapshot", get(snapshot))
        .route("/series", get(series))
        .route("/coverage", get(coverage))
        .route("/actions", get(list_actions))
        .route("/actions/:id/run", post(run_action))
        .route("/rules", get(list_rules))
        .route("/rules/:id", put(put_rule))
        .route("/rules/:id", delete(delete_rule))
        .route("/alerts", get(list_alerts))
        .route("/alerts/:id/ack", post(ack_alert))
        .route("/alerts/:id/snooze", post(snooze_alert))
        .route("/backtest", post(backtest))
        .route("/diagnostics", get(diagnostics))
        .route("/telemetry", get(ws_telemetry))
        .route("/shell", get(ws_shell))
        .layer(middleware::from_fn_with_state(state.clone(), auth))
        .with_state(state)
}

/// Bearer-token gate on every request. WebSocket upgrades carry the token as
/// `?token=` because the browser/RN WS API can't set headers.
async fn auth(
    State(state): State<AppState>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let want = state.cfg().await.token.clone();
    let header_ok = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .map(|h| h.strip_prefix("Bearer ").unwrap_or("") == want)
        .unwrap_or(false);
    let query_ok = req
        .uri()
        .query()
        .map(|q| q.split('&').any(|kv| kv == format!("token={want}")))
        .unwrap_or(false);
    if header_ok || query_ok {
        next.run(req).await
    } else {
        (StatusCode::UNAUTHORIZED, "unauthorized").into_response()
    }
}

/// Turn a store error into a 500 that says what failed instead of an empty body.
fn store_err(e: anyhow::Error) -> Response {
    tracing::error!("store error: {e:#}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("store error: {e}"),
    )
        .into_response()
}

// -------------------------------------------------------------------- basics

async fn health(State(s): State<AppState>) -> impl IntoResponse {
    let cfg = s.cfg().await;
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "name": cfg.name,
        "uptimeS": (now_ms() - s.started_at) / 1000,
    }))
}

async fn agent_facts(State(s): State<AppState>) -> impl IntoResponse {
    let cfg = s.cfg().await;
    Json(json!({
        "name": cfg.name,
        "hostname": cfg.name,
        "model": read_model(),
        "os": read_os(),
        "agent_version": env!("CARGO_PKG_VERSION"),
        // The Agent's cryptographic identity. Over this LAN transport it is
        // *asserted*, not proved — there is no handshake here, so anything on the
        // network could claim it. The client must show it as unverified until the
        // Noise handshake exists (Phase 3).
        "identity": {
            "publicKey": s.identity.public_key_b64(),
            "fingerprintHex": s.identity.fingerprint_hex(),
            "fingerprintWords": s.identity.fingerprint_words(),
            "provenByHandshake": false,
        },
        // What this build can actually do, so the client never offers a feature
        // the Agent would have to fake.
        "capabilities": {
            "series": true,
            "actions": !cfg.actions.is_empty(),
            "rules": true,
            "alerts": true,
            "privilegedHelper": actions::helper_socket_path().exists(),
            // The client shows a shell either way, but "can I sudo here?" depends
            // on this, so it is not hidden.
            "shellReattach": true,
            "screen": false,
            "push": false,
        },
    }))
}

async fn snapshot(State(s): State<AppState>) -> Response {
    match s.store.latest() {
        Some(snap) => Json(snap).into_response(),
        None => (StatusCode::SERVICE_UNAVAILABLE, "no sample yet").into_response(),
    }
}

// -------------------------------------------------------------------- series

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SeriesQuery {
    key: String,
    from: Option<i64>,
    to: Option<i64>,
    /// The client passes its chart width so the Agent can pick a tier; the
    /// response says which tier it used.
    max_points: Option<i64>,
}

async fn series(State(s): State<AppState>, Query(q): Query<SeriesQuery>) -> Response {
    let to = q.to.unwrap_or_else(now_ms);
    let from = q.from.unwrap_or(to - 3_600_000);
    let max_points = q.max_points.unwrap_or(600);
    let store = s.store.clone();
    let key = q.key.clone();
    match tokio::task::spawn_blocking(move || store.series(&key, from, to, max_points)).await {
        Ok(Ok(result)) => Json(result).into_response(),
        Ok(Err(e)) => store_err(e),
        Err(e) => store_err(anyhow::anyhow!(e)),
    }
}

#[derive(Deserialize)]
struct RangeQuery {
    from: Option<i64>,
    to: Option<i64>,
}

async fn coverage(State(s): State<AppState>, Query(q): Query<RangeQuery>) -> Response {
    let to = q.to.unwrap_or_else(now_ms);
    let from = q.from.unwrap_or(to - 3_600_000);
    match s.store.coverage(from, to) {
        Ok(intervals) => {
            Json(json!({ "from": from, "to": to, "coverage": intervals })).into_response()
        }
        Err(e) => store_err(e),
    }
}

// ------------------------------------------------------------------- actions

/// The shape the client's `AgentAction` expects.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ActionDto {
    id: String,
    category: String,
    name: String,
    command: String,
    expected_duration_s: u64,
    destructive: bool,
    drops_tunnel: bool,
    privileged: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    confirm_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_run: Option<LastRunDto>,
    /// False when the action needs the root helper and it isn't installed. The
    /// UI disables it and says why, instead of letting it fail on tap.
    available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    unavailable_reason: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LastRunDto {
    at: i64,
    exit_code: i32,
    duration_s: f64,
}

async fn list_actions(State(s): State<AppState>) -> Response {
    let cfg = s.cfg().await;
    let runs = match s.store.last_runs() {
        Ok(r) => r,
        Err(e) => return store_err(e),
    };
    let helper_present = actions::helper_socket_path().exists();
    let dtos: Vec<ActionDto> = cfg
        .actions
        .iter()
        .map(|a| {
            let available = !a.privileged || helper_present;
            ActionDto {
                id: a.id.clone(),
                category: a.category.clone(),
                name: a.name.clone(),
                command: a.command.clone(),
                expected_duration_s: a.expected_duration_s,
                destructive: a.destructive,
                drops_tunnel: a.drops_tunnel,
                privileged: a.privileged,
                confirm_text: a.confirm_text.clone(),
                last_run: runs.get(&a.id).map(|r| LastRunDto {
                    at: r.at,
                    exit_code: r.exit_code,
                    duration_s: r.duration_s,
                }),
                available,
                unavailable_reason: (!available)
                    .then(|| "needs the privileged helper, which is not installed".to_string()),
            }
        })
        .collect();
    Json(dtos).into_response()
}

async fn run_action(State(s): State<AppState>, Path(id): Path<String>) -> Response {
    let cfg = s.cfg().await;
    let Some(action) = cfg.action(&id).cloned() else {
        // An unknown id is a 404. There is no path from the network to a shell.
        return (
            StatusCode::NOT_FOUND,
            format!("no action `{id}` in the allow-list"),
        )
            .into_response();
    };

    // Claim the single slot.
    {
        let mut running = s.running_action.lock().await;
        if let Some(other) = running.clone() {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": "another action is running", "runningActionId": other })),
            )
                .into_response();
        }
        *running = Some(id.clone());
    }

    tracing::info!(action = %id, "running action: {}", action.command);
    let outcome = actions::run(&action).await;
    *s.running_action.lock().await = None;

    // Only a real completion is remembered — a helper-missing failure is not a run.
    if outcome.error.is_none() {
        if let Err(e) = s.store.record_run(
            &id,
            ActionRun {
                at: now_ms(),
                exit_code: outcome.exit_code,
                duration_s: outcome.duration_s,
            },
        ) {
            tracing::warn!("could not record the action run: {e:#}");
        }
    }

    let status = if outcome.error.is_some() {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };
    (status, Json(outcome)).into_response()
}

// --------------------------------------------------------------------- rules

async fn list_rules(State(s): State<AppState>) -> Response {
    match s.store.rules() {
        Ok(rules) => Json(rules).into_response(),
        Err(e) => store_err(e),
    }
}

async fn put_rule(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Json(mut rule): Json<Rule>,
) -> Response {
    // The path is authoritative for the id, so a body/URL mismatch can't create
    // a second rule under a name the caller didn't ask for.
    rule.id = id;
    if !matches!(rule.op.as_str(), "above" | "below") {
        return (StatusCode::BAD_REQUEST, "op must be `above` or `below`").into_response();
    }
    if !matches!(rule.severity.as_str(), "info" | "warning" | "critical") {
        return (
            StatusCode::BAD_REQUEST,
            "severity must be info, warning or critical",
        )
            .into_response();
    }
    if !rule.threshold.is_finite() || !rule.dwell_s.is_finite() || rule.dwell_s < 0.0 {
        return (
            StatusCode::BAD_REQUEST,
            "threshold and dwellS must be finite, dwellS ≥ 0",
        )
            .into_response();
    }
    match s.store.upsert_rule(&rule) {
        Ok(()) => Json(rule).into_response(),
        Err(e) => store_err(e),
    }
}

async fn delete_rule(State(s): State<AppState>, Path(id): Path<String>) -> Response {
    match s.store.delete_rule(&id) {
        // Deleting a rule leaves its alert history intact (data-model §7).
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => (StatusCode::NOT_FOUND, "no such rule").into_response(),
        Err(e) => store_err(e),
    }
}

// -------------------------------------------------------------------- alerts

#[derive(Deserialize)]
struct LimitQuery {
    limit: Option<i64>,
}

async fn list_alerts(State(s): State<AppState>, Query(q): Query<LimitQuery>) -> Response {
    match s.store.alerts(q.limit.unwrap_or(200).clamp(1, 2_000)) {
        Ok(alerts) => Json(alerts).into_response(),
        Err(e) => store_err(e),
    }
}

async fn ack_alert(State(s): State<AppState>, Path(id): Path<String>) -> Response {
    match s.store.ack_alert(&id, now_ms()) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => (StatusCode::NOT_FOUND, "no such alert").into_response(),
        Err(e) => store_err(e),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnoozeBody {
    until_ms: i64,
}

async fn snooze_alert(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<SnoozeBody>,
) -> Response {
    match s.store.snooze_alert(&id, body.until_ms) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => (StatusCode::NOT_FOUND, "no such alert").into_response(),
        Err(e) => store_err(e),
    }
}

// ------------------------------------------------------------------ backtest

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BacktestBody {
    series_key: String,
    op: String,
    threshold: f64,
    dwell_s: f64,
    from: i64,
    to: Option<i64>,
}

async fn backtest(State(s): State<AppState>, Json(b): Json<BacktestBody>) -> Response {
    if !matches!(b.op.as_str(), "above" | "below") {
        return (StatusCode::BAD_REQUEST, "op must be `above` or `below`").into_response();
    }
    let to = b.to.unwrap_or_else(now_ms);
    let store = s.store.clone();
    let result = tokio::task::spawn_blocking(move || {
        let spans = rules::backtest(
            &store,
            &b.series_key,
            &b.op,
            b.threshold,
            b.dwell_s,
            b.from,
            to,
        )?;
        let coverage = store.coverage(b.from, to)?;
        Ok::<_, anyhow::Error>((spans, coverage))
    })
    .await;

    match result {
        Ok(Ok((spans, coverage))) => Json(json!({
            "spans": spans,
            "count": spans.len(),
            // The preview is only as good as the history behind it, so say what
            // history there was rather than implying the whole window was tested.
            "coverage": coverage,
            "from": b.from,
            "to": to,
        }))
        .into_response(),
        Ok(Err(e)) => store_err(e),
        Err(e) => store_err(anyhow::anyhow!(e)),
    }
}

// --------------------------------------------------------------- diagnostics

async fn diagnostics(State(s): State<AppState>) -> Response {
    let cfg = s.cfg().await;
    let (live_shells, detached_shells) = s.shells.stats();
    let counts = match s.store.counts() {
        Ok(c) => c,
        Err(e) => return store_err(e),
    };
    Json(json!({
        "name": cfg.name,
        "version": env!("CARGO_PKG_VERSION"),
        "uptimeS": (now_ms() - s.started_at) / 1000,
        "configSource": cfg.source.as_ref().map(|p| p.display().to_string()),
        "dbPath": cfg.db_path().display().to_string(),
        "samplingIntervalS": cfg.interval_s,
        "store": counts,
        "pendingSamples": s.store.pending_len(),
        "privilegedHelper": actions::helper_socket_path().exists(),
        "actions": cfg.actions.len(),
        "runningActionId": s.running_action.lock().await.clone(),
        "fingerprintHex": s.identity.fingerprint_hex(),
        "trustedDevices": s.identity.trusted_devices().map(|d| d.len()).unwrap_or(0),
        "shellSessions": { "live": live_shells, "awaitingReattach": detached_shells },
        "shellGraceS": cfg.shell_grace_s,
    }))
    .into_response()
}

// ---------------------------------------------------------------- websockets

async fn ws_telemetry(State(s): State<AppState>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| telemetry_socket(socket, s))
}

async fn telemetry_socket(mut socket: WebSocket, s: AppState) {
    // Send the latest immediately, then every broadcast tick.
    if let Some(snap) = s.store.latest() {
        if let Ok(txt) = serde_json::to_string(&snap) {
            let _ = socket.send(Message::Text(txt)).await;
        }
    }
    let mut rx = s.live.subscribe();
    loop {
        tokio::select! {
            msg = rx.recv() => match msg {
                Ok(txt) => { if socket.send(Message::Text(txt)).await.is_err() { break; } }
                Err(broadcast::error::RecvError::Closed) => break,
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    // Say so rather than pretending the stream was continuous.
                    tracing::warn!("telemetry subscriber lagged {n} frames");
                }
            },
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Close(_))) | None => break,
                _ => {}
            }
        }
    }
}

#[derive(Deserialize)]
struct ShellQuery {
    /// A session id from a previous attach, to resume that PTY instead of
    /// starting a new shell.
    session: Option<String>,
}

async fn ws_shell(
    State(s): State<AppState>,
    Query(q): Query<ShellQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    let shells = s.shells.clone();
    ws.on_upgrade(move |socket| shell::handle_shell(socket, shells, q.session))
}

fn read_model() -> String {
    std::fs::read_to_string("/proc/device-tree/model")
        .map(|s| s.trim_end_matches('\0').trim().to_string())
        .unwrap_or_else(|_| "Raspberry Pi".into())
}

fn read_os() -> String {
    std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|t| {
            t.lines().find_map(|l| {
                l.strip_prefix("PRETTY_NAME=")
                    .map(|v| v.trim_matches('"').to_string())
            })
        })
        .unwrap_or_else(|| "Linux".into())
}

// -------------------------------------------------------- background workers

/// Sample → store → broadcast → evaluate rules. The one loop that must never die.
pub fn spawn_sampler(state: AppState) {
    tokio::spawn(async move {
        let mut sampler = crate::metrics::Sampler::new();
        let mut engine = Engine::new();
        let mut since_flush = 0usize;
        loop {
            let cfg = state.cfg().await;
            let interval = cfg.interval_s;
            // Reads of /proc and /sys are microseconds, and the SQLite work is
            // batched, so this stays on the async thread rather than paying for
            // a spawn_blocking hop every tick.
            let values = sampler.sample();
            let snap = crate::store::Snapshot {
                produced_at: now_ms(),
                stale_after: interval * 3_000,
                very_stale_after: interval * 12_000,
                values: values.clone(),
            };
            state.store.push(snap.clone());
            if let Ok(txt) = serde_json::to_string(&snap) {
                let _ = state.live.send(txt);
            }

            match engine.evaluate(&state.store, &cfg.name, &values, snap.produced_at) {
                Ok(outcome) => {
                    for a in &outcome.fired {
                        tracing::warn!(alert = %a.id, "alert fired: {}", a.title);
                    }
                    for id in &outcome.resolved {
                        tracing::info!(alert = %id, "alert resolved");
                    }
                }
                Err(e) => tracing::error!("rule evaluation failed: {e:#}"),
            }

            // Batch the writes: one transaction per ~minute of samples, which is
            // what the SD card wants (data-model §8).
            since_flush += 1;
            let flush_every = (60 / interval.max(1)).max(1) as usize;
            if since_flush >= flush_every {
                since_flush = 0;
                if let Err(e) = state.store.flush() {
                    tracing::error!("flushing samples failed: {e:#}");
                }
            }

            tokio::time::sleep(Duration::from_secs(interval)).await;
        }
    });
}

/// Roll raw samples into tiers and prune per retention, on a schedule.
pub fn spawn_compactor(state: AppState) {
    tokio::spawn(async move {
        loop {
            let cfg = state.cfg().await;
            let every = cfg.storage.compact_interval_s.max(60);
            tokio::time::sleep(Duration::from_secs(every)).await;

            let store = state.store.clone();
            let retention = Retention {
                raw_days: cfg.storage.raw_retention_days,
                t1_days: cfg.storage.rollup_1m_retention_days,
                t2_days: cfg.storage.rollup_10m_retention_days,
                t3_days: cfg.storage.rollup_1h_retention_days,
            };
            // Compaction can touch a lot of rows; keep it off the reactor.
            let done = tokio::task::spawn_blocking(move || {
                store.flush()?;
                let report = store.compact(now_ms(), retention)?;
                store.optimize()?;
                Ok::<_, anyhow::Error>(report)
            })
            .await;
            match done {
                Ok(Ok(r)) => tracing::info!(
                    "compacted: {} buckets rolled, pruned {} raw / {} rollup / {} coverage",
                    r.rolled,
                    r.pruned_raw,
                    r.pruned_rollup,
                    r.pruned_coverage
                ),
                Ok(Err(e)) => tracing::error!("compaction failed: {e:#}"),
                Err(e) => tracing::error!("compaction task panicked: {e}"),
            }
        }
    });
}

/// Watch `agent.toml` and swap the config in when it changes (spec §8).
/// An invalid file leaves the running config alone and logs why.
pub fn spawn_config_watcher(state: AppState) {
    tokio::spawn(async move {
        let mut last_seen = mtime_of(state.cfg().await.as_ref());
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let current = state.cfg().await;
            let Some(path) = current.source.clone() else {
                continue;
            };
            let now = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
            if now == last_seen {
                continue;
            }
            last_seen = now;
            match current.reload() {
                Ok(next) => {
                    if next.bind_addr != current.bind_addr {
                        tracing::warn!(
                            "bind_addr changed to {} — that needs a restart to take effect",
                            next.bind_addr
                        );
                    }
                    tracing::info!(
                        "reloaded {} ({} actions)",
                        path.display(),
                        next.actions.len()
                    );
                    *state.cfg.write().await = Arc::new(next);
                }
                Err(e) => tracing::error!(
                    "{} is invalid ({e}) — keeping the previous configuration",
                    path.display()
                ),
            }
        }
    });
}

fn mtime_of(cfg: &Config) -> Option<std::time::SystemTime> {
    cfg.source
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .and_then(|m| m.modified().ok())
}

/// Flush anything still buffered — called on shutdown so a clean stop doesn't
/// lose the last minute of history.
pub fn flush_on_shutdown(store: &Store) {
    match store.flush() {
        Ok(n) if n > 0 => tracing::info!("flushed {n} buffered samples on shutdown"),
        Ok(_) => {}
        Err(e) => tracing::error!("could not flush on shutdown: {e:#}"),
    }
}

/// Build the shared state. Also seeds the shipped default rules on first run.
pub fn build_state(cfg: Arc<Config>) -> anyhow::Result<AppState> {
    let store = Store::open(&cfg.db_path(), (cfg.interval_s * 3_000) as i64)?;
    let defaults: Vec<Rule> = cfg
        .default_rules
        .iter()
        .map(|r| Rule {
            id: r.id.clone(),
            series_key: r.series_key.clone(),
            op: r.op.clone(),
            threshold: r.threshold,
            dwell_s: r.dwell_s,
            severity: r.severity.clone(),
            enabled: r.enabled,
            notify: r.notify,
        })
        .collect();
    if store.seed_rules_once(&defaults)? {
        tracing::info!("seeded {} default rule(s) from the config", defaults.len());
    }
    let (live, _) = broadcast::channel::<String>(64);
    let shells = shell::Registry::new(cfg.audit_log_path());
    let identity = Arc::new(Identity::load_or_create(&cfg.state_dir)?);
    tracing::info!(
        "identity {} · fingerprint {}",
        identity.public_key_b64(),
        identity.fingerprint_hex()
    );
    Ok(AppState {
        cfg: Arc::new(RwLock::new(cfg)),
        store,
        live,
        running_action: Arc::new(Mutex::new(None)),
        shells,
        identity,
        started_at: now_ms(),
    })
}

/// A one-shot text dump for support (`--diagnostics`, spec §10).
pub fn diagnostics_dump(state: &AppState, cfg: &Config) -> String {
    let mut out = String::new();
    out.push_str(&format!("raspberry-agent {}\n", env!("CARGO_PKG_VERSION")));
    out.push_str(&format!("name: {}\n", cfg.name));
    out.push_str(&format!("model: {}\nos: {}\n", read_model(), read_os()));
    out.push_str(&format!(
        "config: {}\n",
        cfg.source
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "defaults".into())
    ));
    out.push_str(&format!("db: {}\n", cfg.db_path().display()));
    out.push_str(&format!(
        "fingerprint: {} ({})\n",
        state.identity.fingerprint_hex(),
        state.identity.fingerprint_words().join(" ")
    ));
    out.push_str(&format!(
        "trusted devices: {}\n",
        state
            .identity
            .trusted_devices()
            .map(|d| d.len())
            .unwrap_or(0)
    ));
    out.push_str(&format!("sampling: every {}s\n", cfg.interval_s));
    out.push_str(&format!("actions: {}\n", cfg.actions.len()));
    out.push_str(&format!(
        "privileged helper: {}\n",
        if actions::helper_socket_path().exists() {
            "present"
        } else {
            "not installed"
        }
    ));
    let (live_shells, detached_shells) = state.shells.stats();
    out.push_str(&format!(
        "shells: {live_shells} live ({detached_shells} awaiting reattach), grace {}s\n",
        cfg.shell_grace_s
    ));
    match state.store.counts() {
        Ok(c) => out.push_str(&format!(
            "store: {} series, {} raw samples, {} rollup rows, {} coverage intervals, {} alerts\n",
            c.series, c.samples_raw, c.samples_rollup, c.coverage_intervals, c.alerts
        )),
        Err(e) => out.push_str(&format!("store: unreadable ({e})\n")),
    }
    match state.store.rules() {
        Ok(rs) => {
            out.push_str(&format!("rules: {}\n", rs.len()));
            for r in rs {
                out.push_str(&format!(
                    "  {} {} {} {} (dwell {}s, {}, {})\n",
                    r.id,
                    r.series_key,
                    r.op,
                    r.threshold,
                    r.dwell_s,
                    r.severity,
                    if r.enabled { "enabled" } else { "disabled" }
                ));
            }
        }
        Err(e) => out.push_str(&format!("rules: unreadable ({e})\n")),
    }
    out
}

/// Series the store knows about, for support output.
pub fn known_series(store: &Store) -> HashMap<String, bool> {
    store
        .series_keys()
        .unwrap_or_default()
        .into_iter()
        .map(|k| (k, true))
        .collect()
}
