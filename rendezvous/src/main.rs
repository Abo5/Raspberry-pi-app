//! The Rendezvous service binary.
//!
//! Runs on a small VPS. Terminate TLS in front of it (nginx/Caddy) or behind a
//! load balancer — this process speaks plain HTTP so the deployment owns the
//! certificate, which is also what lets it be self-hosted easily.

use std::sync::Arc;

use raspberry_rendezvous::broker::{Broker, Limits};
use raspberry_rendezvous::push::NullPusher;
use raspberry_rendezvous::server::{now_ms, router, spawn_pruner, AppState};
use raspberry_rendezvous::store::Store;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "raspberry_rendezvous=info".into()),
        )
        .init();

    let bind = std::env::var("RDV_BIND").unwrap_or_else(|_| "0.0.0.0:8080".into());
    let db_path = std::env::var("RDV_DB").unwrap_or_else(|_| "rendezvous.db".into());
    let max_age_days: i64 = std::env::var("RDV_MAX_AGE_DAYS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(90);

    // The salt makes stored hashes deployment-specific. Losing it only means push
    // registrations must be redone, so a generated one is an acceptable default —
    // but a real deployment should pin it so a restart doesn't invalidate them.
    let salt = match std::env::var("RDV_SALT") {
        Ok(s) if !s.is_empty() => s,
        _ => {
            tracing::warn!(
                "RDV_SALT is not set — generating a random one. Every restart will \
                 invalidate existing push registrations. Set RDV_SALT in production."
            );
            random_salt()
        }
    };

    let store = Store::open(std::path::Path::new(&db_path), &salt)?;
    let state = AppState {
        broker: Broker::new(Limits::default()),
        store: store.clone(),
        pusher: Arc::new(NullPusher::default()),
        started_at: now_ms(),
    };

    spawn_pruner(store, max_age_days);

    let listener = tokio::net::TcpListener::bind(&bind).await?;
    tracing::info!("Rendezvous listening on {bind} · store {db_path}");
    tracing::info!(
        "push delivery is not configured: /wake authenticates and records, but sends \
         nothing until APNs credentials exist (Phase 4)"
    );

    axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            tracing::info!("shutting down");
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("shutting down");
}

fn random_salt() -> String {
    use rand::Rng;
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut rng = rand::thread_rng();
    (0..32)
        .map(|_| CHARS[rng.gen_range(0..CHARS.len())] as char)
        .collect()
}
