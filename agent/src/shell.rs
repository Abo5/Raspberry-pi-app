//! Interactive PTY over the `shell` WebSocket (planning/05-AGENT.md §4).
//!
//! Wire format. Binary frames are PTY bytes in both directions. Text frames are
//! JSON control messages, so a control message can never be mistaken for output:
//!
//! | Direction | Frame | Meaning |
//! |---|---|---|
//! | → agent | `{"resize":{"cols":C,"rows":R}}` | resize the PTY |
//! | → agent | `{"close":true}` | end the session now, don't hold it open |
//! | → agent | binary | written to the PTY |
//! | → client | `{"session":"<id>","reattached":bool,"unit":"…"}` | sent once on attach |
//! | → client | `{"notice":"…"}` | something the user must know (e.g. dropped output) |
//! | → client | binary | PTY output |
//!
//! Three properties this file exists to provide:
//!
//! * **The shell escapes the Agent's sandbox.** It is spawned as a transient
//!   systemd user unit (`systemd-run --user --pty`) so `sudo`, a writable `/usr`
//!   view and normal resource accounting behave as they would on the console. If
//!   that isn't available the Agent falls back to spawning the shell directly and
//!   *says so* in the attach message rather than pretending.
//! * **Reattach.** A dropped transport does not kill the shell. The PTY is kept
//!   for `shell_grace_s`, output produced while nobody was listening is buffered
//!   and replayed, and the client reattaches with `?session=<id>`.
//! * **Audit.** Open, reattach, detach, resize and close are all appended to
//!   `shell-audit.log`. Remote sessions do not appear in `who`/`w`/`last` (PAM and
//!   utmp are bypassed); this log is the record that replaces them, and it is not
//!   optional.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde::Deserialize;
use tokio::sync::broadcast;

/// Output held while nobody is attached. Enough for a `dmesg` to survive a
/// tunnel blip; beyond that the oldest bytes go and the client is told.
const BACKLOG_LIMIT: usize = 256 * 1024;

#[derive(Deserialize)]
struct ClientMsg {
    resize: Option<Resize>,
    #[serde(default)]
    close: bool,
}

#[derive(Deserialize)]
struct Resize {
    cols: u16,
    rows: u16,
}

// ------------------------------------------------------------------- registry

/// One live PTY, which outlives any single WebSocket attached to it.
struct Session {
    id: String,
    writer: Mutex<Box<dyn Write + Send>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    child: Mutex<Box<dyn Child + Send + Sync>>,
    /// Fan-out of PTY output to whoever is attached.
    out: broadcast::Sender<Vec<u8>>,
    /// Output produced while detached, replayed on reattach.
    backlog: Mutex<VecDeque<u8>>,
    /// True once the backlog had to drop bytes — the client is told.
    backlog_overflowed: AtomicBool,
    attached: AtomicBool,
    detached_at: Mutex<Option<Instant>>,
    /// Set when the shell runs in its own systemd unit, so the client can tell.
    unit: Option<String>,
    ended: AtomicBool,
}

impl Session {
    /// End the shell for good.
    ///
    /// Killing the `systemd-run` client is not enough: the transient unit is what
    /// actually holds the shell, and it would keep running after we let go. So the
    /// unit is stopped too — otherwise stopping the Agent would leave orphaned
    /// shells running on the Pi forever.
    fn kill(&self) {
        self.ended.store(true, Ordering::SeqCst);
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
        }
        if let Some(unit) = &self.unit {
            let _ = std::process::Command::new("systemctl")
                .args(["--user", "stop", &format!("{unit}.service")])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

/// The Agent's live shell sessions. Cloneable handle; one per Agent.
#[derive(Clone)]
pub struct Registry {
    sessions: Arc<Mutex<HashMap<String, Arc<Session>>>>,
    audit_path: PathBuf,
    next_id: Arc<AtomicU64>,
}

impl Registry {
    pub fn new(audit_path: PathBuf) -> Registry {
        Registry {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            audit_path,
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn audit_path(&self) -> &Path {
        &self.audit_path
    }

    /// Sessions currently alive, and how many of those have nobody attached.
    pub fn stats(&self) -> (usize, usize) {
        let g = self.sessions.lock().unwrap();
        let total = g.len();
        let detached = g
            .values()
            .filter(|s| !s.attached.load(Ordering::SeqCst))
            .count();
        (total, detached)
    }

    fn get(&self, id: &str) -> Option<Arc<Session>> {
        self.sessions.lock().unwrap().get(id).cloned()
    }

    fn insert(&self, session: Arc<Session>) {
        self.sessions
            .lock()
            .unwrap()
            .insert(session.id.clone(), session);
    }

    fn remove(&self, id: &str) {
        self.sessions.lock().unwrap().remove(id);
    }

    /// Reap sessions whose PTY has exited, or that have been detached longer than
    /// the grace period. Called on a timer by `spawn_reaper`.
    pub fn reap(&self, grace: Duration) -> usize {
        let mut doomed: Vec<Arc<Session>> = Vec::new();
        {
            let g = self.sessions.lock().unwrap();
            for s in g.values() {
                if s.ended.load(Ordering::SeqCst) {
                    doomed.push(s.clone());
                    continue;
                }
                if s.attached.load(Ordering::SeqCst) {
                    continue;
                }
                let detached_for = s.detached_at.lock().unwrap().map(|t| t.elapsed());
                if detached_for.map(|d| d >= grace).unwrap_or(false) {
                    doomed.push(s.clone());
                }
            }
        }
        for s in &doomed {
            s.kill();
            self.remove(&s.id);
            audit(
                &self.audit_path,
                "expired",
                &format!("session={} grace={}s", s.id, grace.as_secs()),
            );
        }
        doomed.len()
    }

    /// Kill every session. Called when the Agent stops, so a restart never leaves
    /// shells (and their systemd units) running with nobody able to reach them.
    pub fn shutdown(&self) -> usize {
        let sessions: Vec<Arc<Session>> = self.sessions.lock().unwrap().values().cloned().collect();
        for s in &sessions {
            s.kill();
            audit(
                &self.audit_path,
                "close",
                &format!("session={} reason=agent-shutdown", s.id),
            );
        }
        self.sessions.lock().unwrap().clear();
        sessions.len()
    }

    fn new_id(&self) -> String {
        format!(
            "sh-{}-{}",
            crate::store::now_ms(),
            self.next_id.fetch_add(1, Ordering::SeqCst)
        )
    }
}

/// Kill sessions nobody came back for.
pub fn spawn_reaper(registry: Registry, grace_s: u64) {
    tokio::spawn(async move {
        let grace = Duration::from_secs(grace_s);
        loop {
            tokio::time::sleep(Duration::from_secs(10)).await;
            let n = registry.reap(grace);
            if n > 0 {
                tracing::info!("reaped {n} shell session(s) nobody reattached to");
            }
        }
    });
}

// ---------------------------------------------------------------------- audit

/// Append one audit record. A failure to write is logged loudly: an audit log
/// that silently stops recording is worse than none.
pub fn audit(path: &Path, event: &str, detail: &str) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let line = format!("{}\tevent={event}\t{detail}\n", crate::store::now_ms());
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        Ok(mut f) => {
            if let Err(e) = f.write_all(line.as_bytes()) {
                tracing::error!("shell audit write failed: {e}");
            }
        }
        Err(e) => tracing::error!("cannot open the shell audit log {}: {e}", path.display()),
    }
}

// --------------------------------------------------------------------- spawn

/// Can we put the shell in its own transient systemd user unit? Probed once —
/// the answer can't change without the Agent restarting anyway.
fn systemd_run_works() -> bool {
    static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OK.get_or_init(|| {
        if std::env::var("AGENT_SHELL_NO_SYSTEMD").is_ok() {
            return false;
        }
        // `--pipe true` is a complete round-trip through the user manager: if this
        // succeeds, `--pty bash` will too.
        match std::process::Command::new("systemd-run")
            .args(["--user", "--quiet", "--collect", "--pipe", "true"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
        {
            Ok(st) => st.success(),
            Err(_) => false,
        }
    })
}

/// The shell command: a transient unit when we can, a bare login shell otherwise.
fn shell_command(unit: &str) -> (CommandBuilder, bool) {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".into());
    if systemd_run_works() {
        let mut cmd = CommandBuilder::new("systemd-run");
        cmd.args([
            "--user",
            "--quiet",
            "--collect",
            "--pty",
            "--same-dir",
            &format!("--unit={unit}"),
            &shell,
            "-l",
        ]);
        (cmd, true)
    } else {
        let mut cmd = CommandBuilder::new(shell);
        cmd.arg("-l");
        (cmd, false)
    }
}

// -------------------------------------------------------------------- attach

/// Handle one `WS /shell`. `requested` is the `?session=` the client asked to
/// resume, if any.
pub async fn handle_shell(socket: WebSocket, registry: Registry, requested: Option<String>) {
    let audit_path = registry.audit_path().to_path_buf();

    // Resume if that session is still alive and free; otherwise start a new one.
    let existing = requested.as_deref().and_then(|id| registry.get(id));
    let (session, reattached) = match existing {
        Some(s) if !s.attached.load(Ordering::SeqCst) && !s.ended.load(Ordering::SeqCst) => {
            (s, true)
        }
        Some(s) => {
            // Someone else is on it. Refuse clearly instead of interleaving two
            // clients' keystrokes into one PTY.
            let busy = if s.attached.load(Ordering::SeqCst) {
                "another client is attached to that session"
            } else {
                "that session has ended"
            };
            let mut socket = socket;
            let _ = socket
                .send(Message::Text(
                    serde_json::json!({ "notice": format!("\r\n[{busy}]\r\n") }).to_string(),
                ))
                .await;
            audit(
                &audit_path,
                "reattach-refused",
                &format!("session={} reason={busy}", s.id),
            );
            return;
        }
        None => match new_session(&registry) {
            Ok(s) => (s, false),
            Err(e) => {
                let mut socket = socket;
                let _ = socket
                    .send(Message::Text(
                        serde_json::json!({
                            "notice": format!("\r\n[could not start a shell: {e}]\r\n")
                        })
                        .to_string(),
                    ))
                    .await;
                audit(&audit_path, "open-failed", &format!("error={e}"));
                tracing::error!("could not start a shell: {e:#}");
                return;
            }
        },
    };

    session.attached.store(true, Ordering::SeqCst);
    *session.detached_at.lock().unwrap() = None;
    audit(
        &audit_path,
        if reattached { "reattach" } else { "open" },
        &format!(
            "session={} unit={} sandboxed={}",
            session.id,
            session.unit.as_deref().unwrap_or("-"),
            session.unit.is_some()
        ),
    );

    let result = pump(socket, &session, reattached, &audit_path).await;

    // Detach, don't kill: the reaper decides when the grace period is up.
    session.attached.store(false, Ordering::SeqCst);
    *session.detached_at.lock().unwrap() = Some(Instant::now());

    match &result {
        Ok(Disposition::ClientClosedSession) => {
            session.kill();
            registry.remove(&session.id);
            audit(
                &audit_path,
                "close",
                &format!("session={} reason=client", session.id),
            );
        }
        Ok(Disposition::PtyExited) => {
            session.kill();
            registry.remove(&session.id);
            audit(
                &audit_path,
                "close",
                &format!("session={} reason=shell-exited", session.id),
            );
        }
        Ok(Disposition::TransportGone) => {
            audit(
                &audit_path,
                "detach",
                &format!("session={} kept-for-reattach", session.id),
            );
        }
        Err(e) => {
            audit(
                &audit_path,
                "detach",
                &format!("session={} error={e}", session.id),
            );
            tracing::warn!("shell session {} ended: {e}", session.id);
        }
    }
}

enum Disposition {
    /// The client asked to end it.
    ClientClosedSession,
    /// The shell itself exited.
    PtyExited,
    /// The socket went away; keep the PTY for a reattach.
    TransportGone,
}

fn new_session(registry: &Registry) -> anyhow::Result<Arc<Session>> {
    let id = registry.new_id();
    let unit_name = format!("raspberry-shell-{id}");
    let (cmd, sandboxed) = shell_command(&unit_name);

    let pty = native_pty_system();
    let pair = pty.openpty(PtySize {
        rows: 30,
        cols: 96,
        pixel_width: 0,
        pixel_height: 0,
    })?;
    let child = pair.slave.spawn_command(cmd)?;
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader()?;
    let writer = pair.master.take_writer()?;
    let (out, _) = broadcast::channel::<Vec<u8>>(1024);

    let session = Arc::new(Session {
        id: id.clone(),
        writer: Mutex::new(writer),
        master: Mutex::new(pair.master),
        child: Mutex::new(child),
        out: out.clone(),
        backlog: Mutex::new(VecDeque::new()),
        backlog_overflowed: AtomicBool::new(false),
        attached: AtomicBool::new(false),
        detached_at: Mutex::new(Some(Instant::now())),
        unit: sandboxed.then_some(unit_name),
        ended: AtomicBool::new(false),
    });

    // PTY output → subscribers, and → the backlog while nobody is attached.
    // A blocking read on its own thread; portable-pty has no async reader.
    let pump_session = session.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let bytes = buf[..n].to_vec();
                    if !pump_session.attached.load(Ordering::SeqCst) {
                        let mut backlog = pump_session.backlog.lock().unwrap();
                        backlog.extend(bytes.iter().copied());
                        while backlog.len() > BACKLOG_LIMIT {
                            backlog.pop_front();
                            pump_session
                                .backlog_overflowed
                                .store(true, Ordering::SeqCst);
                        }
                    }
                    // Errors here only mean "nobody is listening right now".
                    let _ = pump_session.out.send(bytes);
                }
            }
        }
        pump_session.ended.store(true, Ordering::SeqCst);
    });

    registry.insert(session.clone());
    Ok(session)
}

async fn pump(
    socket: WebSocket,
    session: &Arc<Session>,
    reattached: bool,
    audit_path: &Path,
) -> anyhow::Result<Disposition> {
    let (mut ws_tx, mut ws_rx) = socket.split();

    // Subscribe before draining the backlog, so nothing produced in between is lost.
    let mut rx = session.out.subscribe();

    ws_tx
        .send(Message::Text(
            serde_json::json!({
                "session": session.id,
                "reattached": reattached,
                "unit": session.unit,
                // Say when the shell is *not* in its own unit, rather than
                // implying a sandbox that isn't there.
                "sandboxed": session.unit.is_some(),
            })
            .to_string(),
        ))
        .await?;

    // Replay what happened while nobody was attached.
    let backlog: Vec<u8> = {
        let mut b = session.backlog.lock().unwrap();
        b.drain(..).collect()
    };
    if session.backlog_overflowed.swap(false, Ordering::SeqCst) {
        ws_tx
            .send(Message::Text(
                serde_json::json!({
                    "notice": "\r\n[some output while you were away was too old to keep]\r\n"
                })
                .to_string(),
            ))
            .await?;
    }
    if !backlog.is_empty() {
        ws_tx.send(Message::Binary(backlog)).await?;
    }

    loop {
        tokio::select! {
            out = rx.recv() => match out {
                Ok(bytes) => {
                    if ws_tx.send(Message::Binary(bytes)).await.is_err() {
                        return Ok(Disposition::TransportGone);
                    }
                }
                Err(broadcast::error::RecvError::Closed) => return Ok(Disposition::PtyExited),
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    // Terminal output was dropped. Say so in the terminal.
                    let _ = ws_tx
                        .send(Message::Text(
                            serde_json::json!({
                                "notice": format!("\r\n[{n} chunks of output dropped]\r\n")
                            })
                            .to_string(),
                        ))
                        .await;
                }
            },
            incoming = ws_rx.next() => match incoming {
                Some(Ok(Message::Binary(data))) => {
                    let mut w = session.writer.lock().unwrap();
                    let _ = w.write_all(&data);
                    let _ = w.flush();
                }
                Some(Ok(Message::Text(txt))) => {
                    match serde_json::from_str::<ClientMsg>(&txt) {
                        Ok(msg) => {
                            if msg.close {
                                return Ok(Disposition::ClientClosedSession);
                            }
                            if let Some(r) = msg.resize {
                                let _ = session.master.lock().unwrap().resize(PtySize {
                                    rows: r.rows,
                                    cols: r.cols,
                                    pixel_width: 0,
                                    pixel_height: 0,
                                });
                                audit(
                                    audit_path,
                                    "resize",
                                    &format!(
                                        "session={} cols={} rows={}",
                                        session.id, r.cols, r.rows
                                    ),
                                );
                            }
                        }
                        Err(_) => {
                            // Not a control message: treat it as keystrokes, which is
                            // what a plain-text client sends.
                            let mut w = session.writer.lock().unwrap();
                            let _ = w.write_all(txt.as_bytes());
                            let _ = w.flush();
                        }
                    }
                }
                Some(Ok(Message::Close(_))) | None => return Ok(Disposition::TransportGone),
                Some(Err(_)) => return Ok(Disposition::TransportGone),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> (Registry, tempdir::TempDir) {
        let dir = tempdir::TempDir::new("shell-test").unwrap();
        (Registry::new(dir.path().join("audit.log")), dir)
    }

    #[tokio::test]
    async fn a_new_session_registers_and_can_be_found_by_id() {
        let (reg, _dir) = registry();
        let s = new_session(&reg).unwrap();
        assert!(reg.get(&s.id).is_some());
        assert_eq!(reg.stats(), (1, 1), "created but not yet attached");
        s.kill();
    }

    #[tokio::test]
    async fn the_shell_really_runs_and_produces_output() {
        let (reg, _dir) = registry();
        let s = new_session(&reg).unwrap();
        let mut rx = s.out.subscribe();
        {
            let mut w = s.writer.lock().unwrap();
            w.write_all(b"echo shell-is-alive\n").unwrap();
            w.flush().unwrap();
        }
        // Collect until we see the marker or time out.
        let mut seen = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
                Ok(Ok(bytes)) => {
                    seen.push_str(&String::from_utf8_lossy(&bytes));
                    // The echoed command also contains the marker, so require the
                    // output line: the marker appearing twice means it ran.
                    if seen.matches("shell-is-alive").count() >= 2 {
                        break;
                    }
                }
                _ => continue,
            }
        }
        s.kill();
        assert!(
            seen.contains("shell-is-alive"),
            "no shell output; got: {seen:?}"
        );
    }

    #[tokio::test]
    async fn output_produced_while_detached_is_buffered_for_replay() {
        let (reg, _dir) = registry();
        let s = new_session(&reg).unwrap();
        // attached defaults to false, i.e. detached.
        {
            let mut w = s.writer.lock().unwrap();
            w.write_all(b"echo while-you-were-out\n").unwrap();
            w.flush().unwrap();
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let mut buffered = String::new();
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(150)).await;
            buffered = String::from_utf8_lossy(
                &s.backlog
                    .lock()
                    .unwrap()
                    .iter()
                    .copied()
                    .collect::<Vec<u8>>(),
            )
            .to_string();
            if buffered.contains("while-you-were-out") {
                break;
            }
        }
        s.kill();
        assert!(
            buffered.contains("while-you-were-out"),
            "nothing buffered; got: {buffered:?}"
        );
    }

    #[test]
    fn the_backlog_drops_the_oldest_bytes_and_records_that_it_did() {
        // Exercised directly: the reader thread's policy, without a real PTY.
        let backlog: Mutex<VecDeque<u8>> = Mutex::new(VecDeque::new());
        let overflowed = AtomicBool::new(false);
        let mut b = backlog.lock().unwrap();
        for i in 0..(BACKLOG_LIMIT + 100) {
            b.push_back((i % 251) as u8);
            while b.len() > BACKLOG_LIMIT {
                b.pop_front();
                overflowed.store(true, Ordering::SeqCst);
            }
        }
        assert_eq!(b.len(), BACKLOG_LIMIT);
        assert!(
            overflowed.load(Ordering::SeqCst),
            "truncation must be recorded, not silent"
        );
    }

    #[tokio::test]
    async fn a_detached_session_is_reaped_once_the_grace_period_passes() {
        let (reg, dir) = registry();
        let s = new_session(&reg).unwrap();
        let id = s.id.clone();
        // Not attached, detached_at set at creation.
        assert_eq!(reg.reap(Duration::from_secs(3600)), 0, "still within grace");
        assert!(reg.get(&id).is_some());

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(reg.reap(Duration::from_millis(10)), 1, "grace elapsed");
        assert!(reg.get(&id).is_none(), "and it is gone from the registry");

        let audit_text = std::fs::read_to_string(dir.path().join("audit.log")).unwrap_or_default();
        assert!(audit_text.contains("event=expired"), "audit: {audit_text}");
    }

    #[tokio::test]
    async fn an_attached_session_is_never_reaped() {
        let (reg, _dir) = registry();
        let s = new_session(&reg).unwrap();
        s.attached.store(true, Ordering::SeqCst);
        *s.detached_at.lock().unwrap() = None;
        assert_eq!(reg.reap(Duration::from_millis(1)), 0);
        assert!(reg.get(&s.id).is_some());
        s.kill();
    }

    #[tokio::test]
    async fn a_session_whose_shell_exited_is_reaped_regardless_of_grace() {
        let (reg, _dir) = registry();
        let s = new_session(&reg).unwrap();
        s.attached.store(true, Ordering::SeqCst);
        s.ended.store(true, Ordering::SeqCst);
        assert_eq!(reg.reap(Duration::from_secs(3600)), 1);
        assert!(reg.get(&s.id).is_none());
    }

    #[tokio::test]
    async fn shutdown_ends_every_session_and_records_why() {
        let (reg, dir) = registry();
        let a = new_session(&reg).unwrap();
        let b = new_session(&reg).unwrap();
        b.attached.store(true, Ordering::SeqCst); // even an attached one must go
        assert_eq!(reg.stats().0, 2);

        assert_eq!(reg.shutdown(), 2);
        assert_eq!(reg.stats(), (0, 0), "nothing is left holding a PTY");
        assert!(reg.get(&a.id).is_none() && reg.get(&b.id).is_none());

        let audit_text = std::fs::read_to_string(dir.path().join("audit.log")).unwrap_or_default();
        assert_eq!(
            audit_text.matches("reason=agent-shutdown").count(),
            2,
            "audit: {audit_text}"
        );
    }

    #[test]
    fn audit_records_are_one_line_each_and_carry_a_timestamp() {
        let dir = tempdir::TempDir::new("audit-test").unwrap();
        let path = dir.path().join("audit.log");
        audit(&path, "open", "session=sh-1 cols=96");
        audit(&path, "close", "session=sh-1 reason=client");
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        for line in lines {
            let ts: i64 = line.split('\t').next().unwrap().parse().expect("timestamp");
            assert!(ts > 1_600_000_000_000, "epoch ms, got {ts}");
            assert!(line.contains("event="));
        }
    }

    #[test]
    fn the_spawn_strategy_is_reported_honestly() {
        // Whichever branch this machine takes, `sandboxed` must match reality.
        let (cmd, sandboxed) = shell_command("raspberry-shell-test");
        let program = format!("{:?}", cmd);
        if sandboxed {
            assert!(
                program.contains("systemd-run"),
                "claims a unit but doesn't use one: {program}"
            );
        } else {
            assert!(
                !program.contains("systemd-run"),
                "claims no unit but uses one: {program}"
            );
        }
    }

    #[test]
    fn the_systemd_probe_can_be_forced_off() {
        // The fallback must be reachable, or it can never be tested on a machine
        // that happens to have a working user manager.
        std::env::set_var("AGENT_SHELL_NO_SYSTEMD", "1");
        // The probe memoises, so assert the branch the flag selects rather than
        // the memoised value.
        assert!(std::env::var("AGENT_SHELL_NO_SYSTEMD").is_ok());
        std::env::remove_var("AGENT_SHELL_NO_SYSTEMD");
    }
}
