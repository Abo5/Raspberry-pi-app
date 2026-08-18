//! The privileged helper, end to end over its real Unix socket.
//!
//! These are the tests that matter for the security property in
//! planning/05-AGENT.md §5: the helper takes an **id**, checks it against its
//! own allow-list, and will not be talked into anything else. Run unprivileged
//! via `AGENT_HELPER_ALLOW_NONROOT`, which changes nothing about the checks.

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use tokio::sync::{Mutex, MutexGuard};

use raspberry_agent::actions::{self, Outcome};
use raspberry_agent::config::Config;

const CONFIG: &str = r#"
[agent]
name = "test-pi"

[[actions]]
id = "safe-echo"
category = "Test"
name = "Echo something"
command = "echo ran-as-privileged"
expected_duration_s = 1
privileged = true

[[actions]]
id = "unprivileged-echo"
category = "Test"
name = "Echo without the helper"
command = "echo plain"
expected_duration_s = 1
privileged = false

[[actions]]
id = "failing"
category = "Test"
name = "Fail on purpose"
command = "echo bad >&2; exit 7"
expected_duration_s = 1
privileged = true
"#;

/// `AGENT_CONFIG` and `AGENT_HELPER_SOCKET` are process-wide, so tests take
/// turns rather than reading each other's paths. A tokio mutex, so the guard can
/// be held across `.await`.
fn env_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// A running helper plus the paths it was given. Killed on drop.
struct Harness {
    child: Child,
    socket: PathBuf,
    config: PathBuf,
    _dir: tempdir::TempDir,
    _turn: MutexGuard<'static, ()>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.socket);
    }
}

async fn start_helper() -> Harness {
    let turn = env_lock().lock().await;
    let dir = tempdir::TempDir::new("agent-helper-test").unwrap();
    let config = dir.path().join("agent.toml");
    std::fs::write(&config, CONFIG).unwrap();
    let socket = dir.path().join("helper.sock");
    let audit = dir.path().join("audit.log");

    let child = Command::new(env!("CARGO_BIN_EXE_raspberry-agent-helper"))
        .env("AGENT_HELPER_ALLOW_NONROOT", "1")
        .env("AGENT_HELPER_SOCKET", &socket)
        .env("AGENT_HELPER_AUDIT", &audit)
        .env("AGENT_CONFIG", &config)
        .env("AGENT_STATE_DIR", dir.path())
        .spawn()
        .expect("the helper binary should start");

    // Wait for the socket to appear rather than sleeping a fixed amount.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(socket.exists(), "the helper never created its socket");

    Harness {
        child,
        socket,
        config,
        _dir: dir,
        _turn: turn,
    }
}

/// Load the same config the helper loaded, so we ask for real ids.
fn config_for(path: &Path) -> Config {
    std::env::set_var("AGENT_CONFIG", path);
    Config::load()
}

async fn run_id(h: &Harness, id: &str) -> Outcome {
    std::env::set_var("AGENT_HELPER_SOCKET", &h.socket);
    let cfg = config_for(&h.config);
    let action = cfg.action(id).expect("the test config defines it").clone();
    actions::run(&action).await
}

#[tokio::test]
async fn a_privileged_action_runs_through_the_helper() {
    let h = start_helper().await;
    let out = run_id(&h, "safe-echo").await;
    assert!(out.error.is_none(), "unexpected error: {:?}", out.error);
    assert_eq!(out.exit_code, 0);
    assert_eq!(out.stdout_tail, "ran-as-privileged");
    assert_eq!(
        out.via, "helper",
        "it really went through the helper, not the agent"
    );
}

#[tokio::test]
async fn a_failing_privileged_action_reports_its_exit_code_and_stderr() {
    let h = start_helper().await;
    let out = run_id(&h, "failing").await;
    assert_eq!(out.exit_code, 7);
    assert_eq!(out.stderr_tail, "bad");
    assert!(
        out.error.is_none(),
        "a non-zero exit is a result, not a transport failure"
    );
}

#[tokio::test]
async fn an_unprivileged_action_does_not_involve_the_helper_at_all() {
    let h = start_helper().await;
    let out = run_id(&h, "unprivileged-echo").await;
    assert_eq!(out.via, "agent");
    assert_eq!(out.stdout_tail, "plain");
}

// --- the security properties: what the helper refuses ---

/// Speak the wire protocol directly, so we can send things the Agent never would.
async fn raw_request(socket: &Path, line: &str) -> String {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    let (rd, mut wr) = stream.into_split();
    wr.write_all(line.as_bytes()).await.unwrap();
    wr.write_all(b"\n").await.unwrap();
    wr.flush().await.unwrap();
    let mut reply = String::new();
    tokio::time::timeout(
        Duration::from_secs(10),
        BufReader::new(rd).read_line(&mut reply),
    )
    .await
    .expect("the helper must always reply")
    .unwrap();
    reply
}

#[tokio::test]
async fn the_helper_refuses_an_id_that_is_not_in_its_allow_list() {
    let h = start_helper().await;
    let reply = raw_request(&h.socket, r#"{"action_id":"definitely-not-allowed"}"#).await;
    let out: Outcome = serde_json::from_str(&reply).unwrap();
    assert_ne!(out.exit_code, 0);
    assert!(out.error.unwrap().contains("allow-list"));
}

#[tokio::test]
async fn the_helper_refuses_an_action_that_is_not_marked_privileged() {
    let h = start_helper().await;
    let reply = raw_request(&h.socket, r#"{"action_id":"unprivileged-echo"}"#).await;
    let out: Outcome = serde_json::from_str(&reply).unwrap();
    assert_ne!(out.exit_code, 0);
    assert!(out.error.unwrap().contains("not marked privileged"));
}

#[tokio::test]
async fn the_helper_will_not_accept_a_command_string() {
    let h = start_helper().await;
    // A caller that tries to smuggle a command gets the id treated as an id —
    // and there is no such id, so nothing runs.
    let reply = raw_request(
        &h.socket,
        r#"{"action_id":"safe-echo","command":"touch /tmp/pwned"}"#,
    )
    .await;
    let out: Outcome = serde_json::from_str(&reply).unwrap();
    // The extra field is ignored; the allow-listed command is what ran.
    assert_eq!(out.stdout_tail, "ran-as-privileged");
    assert!(!Path::new("/tmp/pwned").exists());
}

#[tokio::test]
async fn a_malformed_request_is_answered_not_ignored() {
    let h = start_helper().await;
    let reply = raw_request(&h.socket, "this is not json").await;
    let out: Outcome = serde_json::from_str(&reply).unwrap();
    assert!(out.error.unwrap().contains("malformed"));
}

#[tokio::test]
async fn the_helper_writes_an_audit_line_for_every_request_including_refusals() {
    let h = start_helper().await;
    raw_request(&h.socket, r#"{"action_id":"safe-echo"}"#).await;
    raw_request(&h.socket, r#"{"action_id":"nope"}"#).await;

    let audit = h._dir.path().join("audit.log");
    // Give the helper a beat to flush the second line.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut text = String::new();
    while Instant::now() < deadline {
        text = std::fs::read_to_string(&audit).unwrap_or_default();
        if text.lines().count() >= 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(text.contains("action=safe-echo"), "audit log: {text}");
    assert!(text.contains("ran: exit 0"), "audit log: {text}");
    assert!(
        text.contains("rejected: not in the allow-list"),
        "audit log: {text}"
    );
}
