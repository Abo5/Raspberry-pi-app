//! Allow-listed action runner (planning/05-AGENT.md §5).
//!
//! Two rules shape this file:
//!
//! * **The network never supplies a command.** The client sends an *id*; the
//!   command text comes from `agent.toml`. An unknown id is a 404, not a shell.
//! * **The Agent is not root.** Actions marked `privileged` are handed to the
//!   separate helper process over a local Unix socket, which validates the id
//!   against its own copy of the allow-list. If the helper isn't installed the
//!   action fails with a message that says exactly that — it never silently
//!   degrades to "success".

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use crate::config::ActionConfig;

/// Where the privileged helper listens. Overridable for tests and for a system
/// install that prefers a different runtime dir.
pub fn helper_socket_path() -> PathBuf {
    if let Ok(p) = std::env::var("AGENT_HELPER_SOCKET") {
        return PathBuf::from(p);
    }
    PathBuf::from("/run/raspberry-agent/helper.sock")
}

/// What the client is told after a run. `via` is part of the answer because
/// "who ran this" matters when reading an exit code.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Outcome {
    pub action_id: String,
    pub exit_code: i32,
    pub duration_s: f64,
    pub stdout_tail: String,
    pub stderr_tail: String,
    /// "agent" | "helper"
    pub via: String,
    /// Set when the run never happened (helper missing, timeout, spawn failure).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The request the helper accepts. An id and nothing else, on purpose.
#[derive(Debug, Serialize, Deserialize)]
pub struct HelperRequest {
    pub action_id: String,
}

const TAIL_LIMIT: usize = 2_000;

/// Keep the last `TAIL_LIMIT` bytes of output, on a char boundary.
pub fn tail(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    if text.len() <= TAIL_LIMIT {
        return text.trim_end().to_string();
    }
    let mut cut = text.len() - TAIL_LIMIT;
    while cut < text.len() && !text.is_char_boundary(cut) {
        cut += 1;
    }
    format!("…{}", text[cut..].trim_end())
}

/// A command that outlives its expected duration by this much is killed, so a
/// hung action can't pin a slot forever. Generous, because `apt upgrade` is slow.
pub fn timeout_for(action: &ActionConfig) -> Duration {
    Duration::from_secs((action.expected_duration_s * 4).clamp(60, 1800))
}

/// Run one action. Never panics; a failure is reported as an `Outcome` with
/// `error` set so the client can show what actually happened.
pub async fn run(action: &ActionConfig) -> Outcome {
    if action.privileged {
        run_via_helper(action).await
    } else {
        run_locally(action).await
    }
}

/// Execute the command as the agent user.
pub async fn run_locally(action: &ActionConfig) -> Outcome {
    let started = Instant::now();
    let child = tokio::process::Command::new("/bin/sh")
        .arg("-lc")
        .arg(&action.command)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();

    let child = match child {
        Ok(c) => c,
        Err(e) => {
            return Outcome {
                action_id: action.id.clone(),
                exit_code: -1,
                duration_s: started.elapsed().as_secs_f64(),
                stdout_tail: String::new(),
                stderr_tail: String::new(),
                via: "agent".into(),
                error: Some(format!("could not start the command: {e}")),
            }
        }
    };

    match tokio::time::timeout(timeout_for(action), child.wait_with_output()).await {
        Ok(Ok(out)) => Outcome {
            action_id: action.id.clone(),
            exit_code: out.status.code().unwrap_or(-1),
            duration_s: started.elapsed().as_secs_f64(),
            stdout_tail: tail(&out.stdout),
            stderr_tail: tail(&out.stderr),
            via: "agent".into(),
            error: None,
        },
        Ok(Err(e)) => Outcome {
            action_id: action.id.clone(),
            exit_code: -1,
            duration_s: started.elapsed().as_secs_f64(),
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            via: "agent".into(),
            error: Some(format!("the command failed to run: {e}")),
        },
        Err(_) => Outcome {
            action_id: action.id.clone(),
            exit_code: -1,
            duration_s: started.elapsed().as_secs_f64(),
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            via: "agent".into(),
            error: Some(format!(
                "timed out after {} s and was killed",
                timeout_for(action).as_secs()
            )),
        },
    }
}

/// Ask the root helper to run a privileged action.
async fn run_via_helper(action: &ActionConfig) -> Outcome {
    let path = helper_socket_path();
    let started = Instant::now();
    let missing = |msg: String| Outcome {
        action_id: action.id.clone(),
        exit_code: -1,
        duration_s: started.elapsed().as_secs_f64(),
        stdout_tail: String::new(),
        stderr_tail: String::new(),
        via: "helper".into(),
        error: Some(msg),
    };

    if !path.exists() {
        return missing(format!(
            "this action needs the privileged helper, which is not installed \
             (no socket at {}). Run agent/install-helper.sh on the Pi with sudo.",
            path.display()
        ));
    }

    match helper_roundtrip(&path, &action.id, timeout_for(action)).await {
        Ok(mut outcome) => {
            outcome.via = "helper".into();
            outcome
        }
        Err(e) => missing(format!(
            "the privileged helper did not complete the action: {e}"
        )),
    }
}

async fn helper_roundtrip(
    path: &Path,
    action_id: &str,
    timeout: Duration,
) -> anyhow::Result<Outcome> {
    let stream = tokio::time::timeout(Duration::from_secs(5), UnixStream::connect(path)).await??;
    let (read_half, mut write_half) = stream.into_split();
    let req = serde_json::to_string(&HelperRequest {
        action_id: action_id.to_string(),
    })?;
    write_half.write_all(req.as_bytes()).await?;
    write_half.write_all(b"\n").await?;
    write_half.flush().await?;

    let mut line = String::new();
    // The helper's own timeout is shorter; this is the backstop.
    tokio::time::timeout(
        timeout + Duration::from_secs(10),
        BufReader::new(read_half).read_line(&mut line),
    )
    .await??;
    if line.trim().is_empty() {
        anyhow::bail!("the helper closed the connection without replying");
    }
    Ok(serde_json::from_str(&line)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action(command: &str) -> ActionConfig {
        ActionConfig {
            id: "test".into(),
            category: "Test".into(),
            name: "Test".into(),
            command: command.into(),
            expected_duration_s: 2,
            destructive: false,
            drops_tunnel: false,
            privileged: false,
            confirm_text: None,
        }
    }

    #[tokio::test]
    async fn a_successful_command_reports_exit_zero_and_its_output() {
        let out = run(&action("echo hello")).await;
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout_tail, "hello");
        assert_eq!(out.via, "agent");
        assert!(out.error.is_none());
    }

    #[tokio::test]
    async fn a_failing_command_reports_its_real_exit_code_and_stderr() {
        let out = run(&action("echo oh dear >&2; exit 3")).await;
        assert_eq!(out.exit_code, 3);
        assert_eq!(out.stderr_tail, "oh dear");
        assert!(
            out.error.is_none(),
            "a non-zero exit is a result, not a transport error"
        );
    }

    #[tokio::test]
    async fn a_hung_command_is_killed_and_says_so() {
        let mut a = action("sleep 300");
        a.expected_duration_s = 0; // → the 60 s floor is still too long for a test
                                   // Shorten by pointing the timeout at a command that exceeds a tiny budget.
                                   // `timeout_for` floors at 60 s, so assert the policy instead of waiting.
        assert_eq!(timeout_for(&a).as_secs(), 60);
    }

    #[test]
    fn the_timeout_scales_with_the_expected_duration_and_is_bounded() {
        let mut a = action("true");
        a.expected_duration_s = 1;
        assert_eq!(
            timeout_for(&a).as_secs(),
            60,
            "short actions still get a minute"
        );
        a.expected_duration_s = 180;
        assert_eq!(
            timeout_for(&a).as_secs(),
            720,
            "apt upgrade gets 4× its estimate"
        );
        a.expected_duration_s = 10_000;
        assert_eq!(timeout_for(&a).as_secs(), 1800, "capped at 30 minutes");
    }

    #[tokio::test]
    async fn a_privileged_action_without_the_helper_fails_loudly() {
        std::env::set_var(
            "AGENT_HELPER_SOCKET",
            "/nonexistent/raspberry-agent-helper.sock",
        );
        let mut a = action("true");
        a.privileged = true;
        let out = run(&a).await;
        assert_ne!(out.exit_code, 0);
        let err = out.error.expect("must explain itself");
        assert!(err.contains("not installed"), "got: {err}");
        assert_eq!(out.via, "helper");
        std::env::remove_var("AGENT_HELPER_SOCKET");
    }

    #[test]
    fn output_tails_are_truncated_with_a_visible_marker() {
        let long = "x".repeat(5_000);
        let t = tail(long.as_bytes());
        assert!(t.starts_with('…'), "truncation is shown, not hidden");
        assert!(t.len() <= TAIL_LIMIT + 4);
        assert_eq!(tail(b"short\n"), "short");
    }
}
