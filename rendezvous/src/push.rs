//! Push wake (RDV-3).
//!
//! The contract is the interesting part: **the payload carries no content**. The
//! Agent asks the service to wake a device; the device then fetches whatever it
//! needs over its own end-to-end-encrypted session and composes the notification
//! text locally. This service has nothing to put in a payload even if it wanted
//! to — it never sees an alert.
//!
//! `Pusher` is a trait so the APNs client can be dropped in for Phase 4 without
//! touching the routing or the store, and so the tests can assert on what was
//! sent. The build ships `NullPusher`, which records the wake and delivers
//! nothing: sending a real push needs an Apple key and a plaintext device token,
//! neither of which exists yet. It is deliberately loud about that rather than
//! pretending to have delivered something.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// A boxed future, so `Pusher` stays object-safe without pulling in
/// `async-trait` for a single method.
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

pub trait Pusher: Send + Sync {
    /// Wake the device registered for this pair. No content, ever.
    fn wake<'a>(&'a self, rendezvous_id: &'a str) -> BoxFuture<'a, Result<(), String>>;
    /// How many wakes have been sent — a counter for `/metrics`, not a log.
    fn sent_count(&self) -> u64;
}

/// Records wakes; delivers nothing. What this build ships.
#[derive(Default)]
pub struct NullPusher {
    sent: AtomicU64,
    /// Only the ids, only in memory, only for tests and `/metrics`.
    pub last: Mutex<Vec<String>>,
}

impl Pusher for NullPusher {
    fn wake<'a>(&'a self, rendezvous_id: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.sent.fetch_add(1, Ordering::Relaxed);
            let mut last = self.last.lock().unwrap();
            last.push(rendezvous_id.to_string());
            // Keep this bounded: it is a debugging aid, not a record.
            if last.len() > 64 {
                last.remove(0);
            }
            tracing::info!(
                "wake requested for a pair, but no APNs credentials are configured — \
                 nothing was delivered (Phase 4)"
            );
            Ok(())
        })
    }

    fn sent_count(&self) -> u64 {
        self.sent.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_wake_carries_only_a_pair_id_and_never_content() {
        let p = NullPusher::default();
        p.wake("rdv-abc").await.unwrap();
        assert_eq!(p.sent_count(), 1);
        // The signature is the guarantee: there is nowhere to put a message.
        assert_eq!(p.last.lock().unwrap().as_slice(), ["rdv-abc"]);
    }

    #[tokio::test]
    async fn the_debug_list_stays_bounded() {
        let p = NullPusher::default();
        for i in 0..100 {
            p.wake(&format!("rdv-{i}")).await.unwrap();
        }
        assert_eq!(p.sent_count(), 100);
        assert!(p.last.lock().unwrap().len() <= 64);
    }
}
