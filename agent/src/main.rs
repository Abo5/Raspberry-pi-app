//! Raspberry App Agent.
//!
//! Phase 1 gave it real telemetry and a real shell over the LAN. Phase 2 adds
//! the parts that make it a system of record rather than a live view: a SQLite
//! time-series store with retention and downsampling, an allow-listed action
//! runner (privileged work delegated to a separate root helper), and a rules
//! engine that owns alert history on the Pi.
//!
//! Phase 3 replaces the bearer token + plain HTTP with the Noise session over
//! Rendezvous. Until then this listens on the LAN only, which is the documented
//! exception in planning/09-SECURITY.md, not an accident.

use std::sync::Arc;

use raspberry_agent::config::Config;
use raspberry_agent::server::{
    build_state, diagnostics_dump, flush_on_shutdown, router, spawn_compactor,
    spawn_config_watcher, spawn_sampler, AppState,
};
use raspberry_agent::shell;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cfg = Arc::new(Config::load());

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| format!("raspberry_agent={}", cfg.log_level).into()),
        )
        .init();

    let state = build_state(cfg.clone())?;

    // `--diagnostics`: dump what support needs and exit, without starting a listener.
    if std::env::args().any(|a| a == "--diagnostics") {
        print!("{}", diagnostics_dump(&state, &cfg));
        return Ok(());
    }

    spawn_sampler(state.clone());
    spawn_compactor(state.clone());
    spawn_config_watcher(state.clone());
    // Shells outlive a dropped transport for this long, then are reaped.
    shell::spawn_reaper(state.shells.clone(), cfg.shell_grace_s);

    print_pairing(&cfg, &state);
    tracing::info!(
        "store: {} · sampling every {}s · {} action(s) · config {}",
        cfg.db_path().display(),
        cfg.interval_s,
        cfg.actions.len(),
        cfg.source
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "built-in defaults".into())
    );

    let listener = tokio::net::TcpListener::bind(&cfg.bind_addr).await?;
    tracing::info!("Agent listening on {}", cfg.bind_addr);

    let shutdown_store = state.store.clone();
    let shutdown_shells = state.shells.clone();
    axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    // A clean stop must not lose the last minute of buffered history, nor leave
    // shell sessions (and their systemd units) running with nobody attached.
    flush_on_shutdown(&shutdown_store);
    let killed = shutdown_shells.shutdown();
    if killed > 0 {
        tracing::info!("ended {killed} shell session(s) on shutdown");
    }
    Ok(())
}

/// Wait for either Ctrl-C or `SIGTERM`.
///
/// `systemctl stop` sends **SIGTERM**, so listening only for Ctrl-C would mean the
/// normal way of stopping the service skipped the final store flush and lost the
/// last minute of history.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("cannot listen for SIGTERM ({e}); Ctrl-C only");
                let _ = tokio::signal::ctrl_c().await;
                tracing::info!("shutting down (interrupt)");
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => tracing::info!("shutting down (interrupt)"),
            _ = term.recv() => tracing::info!("shutting down (terminate)"),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        tracing::info!("shutting down (interrupt)");
    }
}

/// Print the connection details + a QR the client scans. Phase 3 replaces the
/// bearer token with the real key handshake + fingerprint ceremony.
fn print_pairing(cfg: &Config, state: &AppState) {
    use qrcode::{render::unicode, QrCode};

    let ip = local_ip().unwrap_or_else(|| "<pi-ip>".into());
    let port = cfg.bind_addr.rsplit(':').next().unwrap_or("8443");
    let identity = &state.identity;
    // The QR carries the Agent's static public key alongside the LAN details, so
    // a client that later speaks Noise already has the key it needs.
    let payload = serde_json::json!({
        "ip": ip,
        "port": port,
        "token": cfg.token,
        "pubkey": identity.public_key_b64(),
        "fingerprint": identity.fingerprint_hex(),
    })
    .to_string();

    println!("\n  Raspberry App — Agent ready as \"{}\"", cfg.name);
    println!("  Scan this in the app  (I already have the Agent running → scan):\n");
    if let Ok(code) = QrCode::new(payload.as_bytes()) {
        let img = code
            .render::<unicode::Dense1x2>()
            .dark_color(unicode::Dense1x2::Light)
            .light_color(unicode::Dense1x2::Dark)
            .build();
        println!("{img}");
    }
    println!("  Or enter by hand:  {ip}:{port}   token: {}", cfg.token);
    println!(
        "\n  This Pi's fingerprint:  {}",
        identity
            .fingerprint_hex()
            .as_bytes()
            .chunks(4)
            .map(|c| String::from_utf8_lossy(c).to_string())
            .collect::<Vec<_>>()
            .join(" ")
    );
    println!(
        "                         {}",
        identity.fingerprint_words().join(" · ")
    );
    // Say what this does and does not prove, right where the user reads it.
    println!("\n  The app shows the same words once connected. Over this local-network");
    println!("  link they are shown but not cryptographically proved — that arrives");
    println!("  with the end-to-end encrypted transport.\n");
}

fn local_ip() -> Option<String> {
    // Best-effort: the address of the default route interface. Falls back to None.
    let out = std::process::Command::new("hostname")
        .arg("-I")
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout);
    s.split_whitespace().next().map(|x| x.to_string())
}
