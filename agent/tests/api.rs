//! End-to-end tests over the real router: auth, history, actions, rules, alerts,
//! backtest. One check per Phase-2 promise, driven through HTTP exactly as the
//! client drives it (planning/02-SRS.md §4).

use std::sync::{Arc, OnceLock};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use raspberry_agent::config::Config;
use raspberry_agent::server::{build_state, router, AppState};
use raspberry_agent::store::{Snapshot, Store};
use serde_json::{json, Value};
use tokio::sync::{Mutex, MutexGuard};
use tower::ServiceExt;

const TOKEN: &str = "TESTTOKEN";

/// The Agent is configured through the environment, which is process-wide, so
/// tests take turns. Without this they race: one test's `AGENT_STATE_DIR` lands
/// in another's `Config::load`, and the failure looks like a product bug.
/// A tokio mutex (not `std`) so the guard can be held across `.await`.
fn env_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// One test's world: its own database, its own config, and the env turn it needs.
struct Harness {
    state: AppState,
    dir: tempdir::TempDir,
    _turn: MutexGuard<'static, ()>,
}

/// A state backed by a throwaway on-disk database, with a known token.
async fn harness() -> Harness {
    let turn = env_lock().lock().await;
    let dir = tempdir::TempDir::new("agent-api-test").unwrap();
    std::env::set_var("AGENT_STATE_DIR", dir.path());
    std::env::set_var("AGENT_CONFIG", dir.path().join("agent.toml"));
    std::env::set_var("AGENT_TOKEN", TOKEN);
    // Point the helper socket somewhere that certainly doesn't exist, so the
    // "privileged but no helper" path is what's under test.
    std::env::set_var("AGENT_HELPER_SOCKET", dir.path().join("no-helper.sock"));
    let cfg = Arc::new(Config::load());
    let state = build_state(cfg).unwrap();
    Harness {
        state,
        dir,
        _turn: turn,
    }
}

async fn call(state: &AppState, req: Request<Body>) -> (StatusCode, Value) {
    let res = router(state.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes)
        .unwrap_or(Value::String(String::from_utf8_lossy(&bytes).to_string()));
    (status, value)
}

fn get(uri: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header("Authorization", format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .unwrap()
}

fn post(uri: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("Authorization", format!("Bearer {TOKEN}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// Seed some history: a hot stretch in the middle of a cool one.
fn seed(store: &Store, base: i64) {
    for i in 0..30i64 {
        let mut values = raspberry_agent::metrics::Values::new();
        let temp = if (10..20).contains(&i) { 90.0 } else { 50.0 };
        values.insert("cpu.temp_c".into(), temp);
        values.insert("disk.used_pct".into(), 42.0);
        store.push(Snapshot {
            produced_at: base + i * 5_000,
            stale_after: 15_000,
            very_stale_after: 60_000,
            values,
        });
    }
    store.flush().unwrap();
}

#[tokio::test]
async fn a_request_without_the_token_is_rejected() {
    let h = harness().await;
    let state = &h.state;
    let res = router(state.clone())
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_request_with_the_wrong_token_is_rejected() {
    let h = harness().await;
    let state = &h.state;
    let req = Request::builder()
        .uri("/health")
        .header("Authorization", "Bearer NOPE")
        .body(Body::empty())
        .unwrap();
    let (status, _) = call(state, req).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_agent_declares_what_it_can_actually_do() {
    let h = harness().await;
    let state = &h.state;
    let (status, body) = call(state, get("/agent")).await;
    assert_eq!(status, StatusCode::OK);
    let caps = &body["capabilities"];
    assert_eq!(caps["series"], json!(true));
    assert_eq!(caps["rules"], json!(true));
    // Phases 4 and 5 aren't built, so the Agent says so instead of letting the
    // client offer them.
    assert_eq!(caps["screen"], json!(false));
    assert_eq!(caps["push"], json!(false));
    assert_eq!(caps["privilegedHelper"], json!(false));
}

#[tokio::test]
async fn series_returns_real_samples_and_names_its_tier() {
    let h = harness().await;
    let state = &h.state;
    let base = 1_700_000_000_000;
    seed(&state.store, base);

    let (status, body) = call(
        state,
        get(&format!(
            "/series?key=cpu.temp_c&from={base}&to={}",
            base + 150_000
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["rollup"], json!("raw"));
    assert_eq!(body["samples"].as_array().unwrap().len(), 30);
    // Coverage is reported so the client can draw gaps instead of guessing.
    assert!(!body["coverage"].as_array().unwrap().is_empty());
    let stats = &body["stats"];
    assert_eq!(stats["max"], json!(90.0));
    assert_eq!(stats["min"], json!(50.0));
}

#[tokio::test]
async fn series_states_when_a_window_was_only_partly_covered() {
    let h = harness().await;
    let state = &h.state;
    let base = 1_700_000_000_000;
    seed(&state.store, base); // covers ~145 s
    let to = base + 3_600_000; // ask for an hour
    let (_, body) = call(
        state,
        get(&format!("/series?key=cpu.temp_c&from={base}&to={to}")),
    )
    .await;
    let excluded = body["stats"]["excludedMs"].as_i64().unwrap();
    assert!(
        excluded > 3_400_000,
        "the uncovered ~57 min is declared, got {excluded}"
    );
}

#[tokio::test]
async fn an_unknown_series_is_an_empty_answer_not_an_error() {
    let h = harness().await;
    let state = &h.state;
    let (status, body) = call(state, get("/series?key=made.up.key")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["samples"].as_array().unwrap().is_empty());
    assert_eq!(body["stats"], Value::Null);
}

#[tokio::test]
async fn actions_come_from_the_allow_list_with_their_metadata() {
    let h = harness().await;
    let state = &h.state;
    let (status, body) = call(state, get("/actions")).await;
    assert_eq!(status, StatusCode::OK);
    let list = body.as_array().unwrap();
    assert!(!list.is_empty(), "the shipped config seeds a few actions");

    let reboot = list
        .iter()
        .find(|a| a["id"] == json!("reboot"))
        .expect("reboot is shipped");
    // Everything the confirmation UI needs, from the Agent, never guessed.
    assert_eq!(reboot["destructive"], json!(true));
    assert_eq!(reboot["dropsTunnel"], json!(true));
    assert!(
        reboot["command"].as_str().unwrap().contains("reboot"),
        "the literal command is shown"
    );
    assert!(reboot["confirmText"].as_str().unwrap().len() > 10);
    // It needs the helper, which isn't installed here — so it is offered as
    // unavailable with a reason rather than failing on tap.
    assert_eq!(reboot["available"], json!(false));
    assert!(reboot["unavailableReason"]
        .as_str()
        .unwrap()
        .contains("helper"));
}

#[tokio::test]
async fn running_an_unknown_action_is_a_404_and_never_a_shell() {
    let h = harness().await;
    let state = &h.state;
    // A shell-shaped id is still just an id that isn't in the allow-list.
    let (status, _) = call(state, post("/actions/rm%20-rf%20~%2F/run", json!({}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(state, post("/actions/not-an-action/run", json!({}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_privileged_action_without_the_helper_fails_with_an_explanation() {
    let h = harness().await;
    let state = &h.state;
    let (status, body) = call(state, post("/actions/apt-upgrade/run", json!({}))).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        body["error"].as_str().unwrap().contains("not installed"),
        "got {body}"
    );
    // A failed-to-start action is not recorded as a run.
    let (_, actions) = call(state, get("/actions")).await;
    let apt = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == json!("apt-upgrade"))
        .unwrap()
        .clone();
    assert_eq!(apt["lastRun"], Value::Null);
}

#[tokio::test]
async fn rules_can_be_listed_created_and_deleted() {
    let h = harness().await;
    let state = &h.state;
    let (status, body) = call(state, get("/rules")).await;
    assert_eq!(status, StatusCode::OK);
    let seeded = body.as_array().unwrap().len();
    assert!(seeded >= 2, "the shipped config seeds default rules");

    let rule = json!({
        "id": "ignored-in-favour-of-the-path",
        "seriesKey": "cpu.temp_c",
        "op": "above",
        "threshold": 82.5,
        "dwellS": 30.0,
        "severity": "critical",
        "enabled": true,
        "notify": true
    });
    let req = Request::builder()
        .method("PUT")
        .uri("/rules/my-rule")
        .header("Authorization", format!("Bearer {TOKEN}"))
        .header("content-type", "application/json")
        .body(Body::from(rule.to_string()))
        .unwrap();
    let (status, body) = call(state, req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], json!("my-rule"), "the path wins over the body");

    let (_, body) = call(state, get("/rules")).await;
    assert_eq!(body.as_array().unwrap().len(), seeded + 1);

    let req = Request::builder()
        .method("DELETE")
        .uri("/rules/my-rule")
        .header("Authorization", format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .unwrap();
    let res = router(state.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn an_invalid_rule_is_refused_rather_than_stored_half_applied() {
    let h = harness().await;
    let state = &h.state;
    for bad in [
        json!({"id":"x","seriesKey":"cpu.temp_c","op":"sideways","threshold":1.0,"dwellS":1.0,"severity":"warning","enabled":true,"notify":true}),
        json!({"id":"x","seriesKey":"cpu.temp_c","op":"above","threshold":1.0,"dwellS":-5.0,"severity":"warning","enabled":true,"notify":true}),
        json!({"id":"x","seriesKey":"cpu.temp_c","op":"above","threshold":1.0,"dwellS":1.0,"severity":"loud","enabled":true,"notify":true}),
    ] {
        let req = Request::builder()
            .method("PUT")
            .uri("/rules/x")
            .header("Authorization", format!("Bearer {TOKEN}"))
            .header("content-type", "application/json")
            .body(Body::from(bad.to_string()))
            .unwrap();
        let (status, _) = call(state, req).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "should reject {bad}");
    }
}

#[tokio::test]
async fn backtest_reports_the_spans_and_the_history_it_had() {
    let h = harness().await;
    let state = &h.state;
    let base = 1_700_000_000_000;
    seed(&state.store, base);
    let body = json!({
        "seriesKey": "cpu.temp_c",
        "op": "above",
        "threshold": 80.0,
        "dwellS": 30.0,
        "from": base,
        "to": base + 150_000
    });
    let (status, body) = call(state, post("/backtest", body)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["count"], json!(1), "one hot stretch: {body}");
    let span = &body["spans"][0];
    assert_eq!(span["from"], json!(base + 50_000));
    assert_eq!(span["to"], json!(base + 100_000));
    // The preview says which history it was computed over.
    assert!(!body["coverage"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn a_backtest_with_a_bad_operator_is_refused() {
    let h = harness().await;
    let state = &h.state;
    let body = json!({"seriesKey":"cpu.temp_c","op":"nope","threshold":1.0,"dwellS":1.0,"from":0});
    let (status, _) = call(state, post("/backtest", body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn alerts_can_be_acked_and_snoozed_but_not_deleted() {
    let h = harness().await;
    let state = &h.state;
    // Fire one by evaluating a zero-dwell rule.
    let rule = raspberry_agent::store::Rule {
        id: "hot".into(),
        series_key: "cpu.temp_c".into(),
        op: "above".into(),
        threshold: 10.0,
        dwell_s: 0.0,
        severity: "critical".into(),
        enabled: true,
        notify: true,
    };
    state.store.upsert_rule(&rule).unwrap();
    let mut values = raspberry_agent::metrics::Values::new();
    values.insert("cpu.temp_c".into(), 95.0);
    let mut engine = raspberry_agent::rules::Engine::new();
    let out = engine.evaluate(&state.store, "pi", &values, 1_000).unwrap();
    assert_eq!(out.fired.len(), 1);
    let id = out.fired[0].id.clone();

    let (status, body) = call(state, get("/alerts")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_array().unwrap().len(), 1);
    assert_eq!(body[0]["title"], json!("SoC temperature above 10.0 °C"));

    let (status, _) = call(state, post(&format!("/alerts/{id}/ack"), json!({}))).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = call(
        state,
        post(
            &format!("/alerts/{id}/snooze"),
            json!({ "untilMs": 9_999_999 }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (_, body) = call(state, get("/alerts")).await;
    assert!(body[0]["acknowledgedAt"].as_i64().is_some());
    assert_eq!(body[0]["snoozedUntil"], json!(9_999_999));

    // There is no delete route at all — history is the Pi's, not the phone's —
    // so the path doesn't even resolve.
    let req = Request::builder()
        .method("DELETE")
        .uri(format!("/alerts/{id}"))
        .header("Authorization", format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .unwrap();
    let res = router(state.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    // …and the alert is still there.
    let (_, body) = call(state, get("/alerts")).await;
    assert_eq!(body.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn acking_an_alert_that_does_not_exist_is_a_404() {
    let h = harness().await;
    let state = &h.state;
    let (status, _) = call(state, post("/alerts/al-nope/ack", json!({}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn diagnostics_reports_the_real_store_and_config() {
    let h = harness().await;
    let state = &h.state;
    let dir = &h.dir;
    seed(&state.store, 1_700_000_000_000);
    let (status, body) = call(state, get("/diagnostics")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["dbPath"]
        .as_str()
        .unwrap()
        .starts_with(dir.path().to_str().unwrap()));
    assert!(body["store"]["samplesRaw"].as_i64().unwrap() >= 30);
    assert_eq!(body["privilegedHelper"], json!(false));
    assert_eq!(body["runningActionId"], Value::Null);
}

#[tokio::test]
async fn a_snapshot_before_the_first_sample_says_so_rather_than_inventing_one() {
    let h = harness().await;
    let state = &h.state;
    let (status, _) = call(state, get("/snapshot")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}
