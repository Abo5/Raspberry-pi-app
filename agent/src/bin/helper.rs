//! `raspberry-agent-helper` — the privileged half (planning/05-AGENT.md §1, §5).
//!
//! Runs as root. Listens on a local Unix socket and accepts exactly one kind of
//! message: `{"action_id":"…"}`. It then looks that id up in **its own** copy of
//! the allow-list (`/etc/raspberry-agent/agent.toml`, root-owned) and runs the
//! command from there. It never accepts a command string, a path, or an argument
//! from the caller, so compromising the Agent cannot widen what root will do.
//!
//! Access control is layered:
//!   1. the socket's directory and mode restrict who can connect at all;
//!   2. `SO_PEERCRED` optionally pins the caller's uid (`AGENT_HELPER_UID`);
//!   3. the id must exist in the allow-list *and* be marked `privileged`.
//!
//! Every request is appended to an audit log, accepted or not.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use raspberry_agent::actions::{self, HelperRequest, Outcome};
use raspberry_agent::config::Config;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "raspberry_agent_helper=info".into()),
        )
        .init();

    let is_root = unsafe { libc::geteuid() } == 0;
    if !is_root && std::env::var("AGENT_HELPER_ALLOW_NONROOT").is_err() {
        anyhow::bail!(
            "raspberry-agent-helper must run as root (it exists to execute the privileged \
             actions the Agent itself is not allowed to run). Set AGENT_HELPER_ALLOW_NONROOT=1 \
             to run it unprivileged for testing."
        );
    }

    // The helper's own view of the allow-list. Deliberately loaded here rather
    // than accepted from the Agent.
    let cfg = Config::load();
    let privileged: Vec<&str> = cfg
        .actions
        .iter()
        .filter(|a| a.privileged)
        .map(|a| a.id.as_str())
        .collect();
    tracing::info!(
        "helper starting · config {} · {} privileged action(s): {}",
        cfg.source
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "built-in defaults".into()),
        privileged.len(),
        if privileged.is_empty() {
            "none".to_string()
        } else {
            privileged.join(", ")
        }
    );

    let socket = actions::helper_socket_path();
    let listener = bind(&socket)?;
    tracing::info!("helper listening on {}", socket.display());

    let audit = audit_path();
    let allowed_uid: Option<u32> = std::env::var("AGENT_HELPER_UID")
        .ok()
        .and_then(|v| v.parse().ok());

    // Remove the socket on Ctrl-C / systemd stop so the next start is clean.
    let cleanup = socket.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = std::fs::remove_file(&cleanup);
            std::process::exit(0);
        }
    });

    loop {
        let (stream, _) = match listener.accept().await {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("accept failed: {e}");
                continue;
            }
        };
        let cfg = cfg.clone();
        let audit = audit.clone();
        tokio::spawn(async move {
            if let Err(e) = serve(stream, &cfg, &audit, allowed_uid).await {
                tracing::warn!("request failed: {e}");
            }
        });
    }
}

fn bind(socket: &Path) -> anyhow::Result<UnixListener> {
    // The kernel's sockaddr_un is ~108 bytes; a long override would otherwise
    // fail with an opaque "path must be shorter than SUN_LEN".
    const SUN_LEN: usize = 100;
    if socket.as_os_str().len() > SUN_LEN {
        anyhow::bail!(
            "the socket path is {} characters, which is longer than the {SUN_LEN} a Unix socket \
             allows: {}. Use a shorter AGENT_HELPER_SOCKET (the default /run/raspberry-agent/\
             helper.sock is fine).",
            socket.as_os_str().len(),
            socket.display()
        );
    }
    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // A leftover socket from an unclean stop would block the bind.
    if socket.exists() {
        std::fs::remove_file(socket)?;
    }
    let listener = UnixListener::bind(socket)?;

    // 0660: owner (root) and group. The install script puts the Agent's user in
    // that group, which is what makes the group bit meaningful.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o660))?;
    }
    if let Ok(group) = std::env::var("AGENT_HELPER_GROUP") {
        if let Err(e) = chown_group(socket, &group) {
            tracing::warn!(
                "could not set the socket group to {group}: {e} — only root can connect"
            );
        }
    }
    Ok(listener)
}

/// `chgrp <group> <socket>` without shelling out.
fn chown_group(path: &Path, group: &str) -> anyhow::Result<()> {
    use std::ffi::CString;
    let name = CString::new(group)?;
    let gr = unsafe { libc::getgrnam(name.as_ptr()) };
    if gr.is_null() {
        anyhow::bail!("no such group");
    }
    let gid = unsafe { (*gr).gr_gid };
    let c_path = CString::new(path.as_os_str().as_encoded_bytes())?;
    if unsafe { libc::chown(c_path.as_ptr(), u32::MAX, gid) } != 0 {
        anyhow::bail!(std::io::Error::last_os_error());
    }
    Ok(())
}

async fn serve(
    stream: UnixStream,
    cfg: &Config,
    audit: &Path,
    allowed_uid: Option<u32>,
) -> anyhow::Result<()> {
    let peer_uid = stream.peer_cred().ok().map(|c| c.uid());
    let (read_half, mut write_half) = stream.into_split();

    let mut line = String::new();
    // A caller that connects and says nothing must not hold the slot.
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        BufReader::new(read_half).read_line(&mut line),
    )
    .await??;

    let reply = |outcome: Outcome| serde_json::to_string(&outcome).unwrap_or_default();

    let deny = |action_id: &str, msg: String| Outcome {
        action_id: action_id.to_string(),
        exit_code: -1,
        duration_s: 0.0,
        stdout_tail: String::new(),
        stderr_tail: String::new(),
        via: "helper".into(),
        error: Some(msg),
    };

    let req: HelperRequest = match serde_json::from_str(line.trim()) {
        Ok(r) => r,
        Err(e) => {
            audit_line(
                audit,
                peer_uid,
                "<unparseable>",
                "rejected: malformed request",
            );
            let out = deny("", format!("malformed request: {e}"));
            write_half.write_all(reply(out).as_bytes()).await?;
            write_half.write_all(b"\n").await?;
            return Ok(());
        }
    };

    if let (Some(want), Some(got)) = (allowed_uid, peer_uid) {
        if want != got {
            audit_line(audit, peer_uid, &req.action_id, "rejected: uid not allowed");
            let out = deny(
                &req.action_id,
                format!("uid {got} is not allowed to use the helper"),
            );
            write_half.write_all(reply(out).as_bytes()).await?;
            write_half.write_all(b"\n").await?;
            return Ok(());
        }
    }

    // The whole point of the helper: the id is checked against *this* process's
    // allow-list, not the caller's.
    let Some(action) = cfg.action(&req.action_id) else {
        audit_line(
            audit,
            peer_uid,
            &req.action_id,
            "rejected: not in the allow-list",
        );
        let out = deny(
            &req.action_id,
            "that action id is not in the helper's allow-list".into(),
        );
        write_half.write_all(reply(out).as_bytes()).await?;
        write_half.write_all(b"\n").await?;
        return Ok(());
    };
    if !action.privileged {
        audit_line(
            audit,
            peer_uid,
            &req.action_id,
            "rejected: not marked privileged",
        );
        let out = deny(
            &req.action_id,
            "that action is not marked privileged; the Agent should run it itself".into(),
        );
        write_half.write_all(reply(out).as_bytes()).await?;
        write_half.write_all(b"\n").await?;
        return Ok(());
    }

    tracing::info!(action = %action.id, uid = ?peer_uid, "running privileged action: {}", action.command);
    let mut outcome = actions::run_locally(action).await;
    // Whoever asked, this ran here — say so in the reply, not only on the
    // Agent's side of the wire.
    outcome.via = "helper".into();
    audit_line(
        audit,
        peer_uid,
        &action.id,
        &format!(
            "ran: exit {} in {:.1}s",
            outcome.exit_code, outcome.duration_s
        ),
    );
    write_half.write_all(reply(outcome).as_bytes()).await?;
    write_half.write_all(b"\n").await?;
    Ok(())
}

fn audit_path() -> PathBuf {
    if let Ok(p) = std::env::var("AGENT_HELPER_AUDIT") {
        return PathBuf::from(p);
    }
    PathBuf::from("/var/lib/raspberry-agent/helper-audit.log")
}

/// Non-optional audit trail (spec §4's principle, applied to actions).
fn audit_line(path: &Path, uid: Option<u32>, action_id: &str, what: &str) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let ts = raspberry_agent::store::now_ms();
    let uid = uid.map(|u| u.to_string()).unwrap_or_else(|| "?".into());
    let line = format!("{ts}\tuid={uid}\taction={action_id}\t{what}\n");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = f.write_all(line.as_bytes());
    } else {
        tracing::warn!("could not write the audit log at {}", path.display());
    }
}
