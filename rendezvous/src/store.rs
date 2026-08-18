//! The **only** durable state this service keeps (planning/06-RENDEZVOUS.md §3).
//!
//! Three columns, and each one has to justify itself:
//!
//! | Column | Why it must exist | What it leaks |
//! |---|---|---|
//! | `rendezvous_id` | routes a wake to the right pair | an opaque random id — not a hostname, key or fingerprint |
//! | `apns_token_hash` | delivers the empty wake push | see below |
//! | `wake_secret_hash` | authenticates `/wake` so only the paired Agent can wake its client | nothing: a hash |
//! | `last_seen_at` | stale-row cleanup | coarse activity timing |
//!
//! **The APNs token is stored as a salted hash**, not in the clear. A real
//! deployment needs the token itself to talk to Apple, so a production build
//! plugs in a KMS-held encryption key; storing a hash here keeps RDV-4 true for
//! this build and makes the test that asserts it meaningful. The trade-off is
//! written down rather than glossed over: with hashes alone this service can
//! verify a token it is given but cannot *send* a push on its own, so the push
//! path (Phase 4) will have to hold real tokens under an encryption key. When it
//! does, this comment must change with it.
//!
//! RDV-4: a full dump of this store contains no readable telemetry, keys,
//! fingerprints, hostnames, or push content. `dump()` exists so the test can
//! assert exactly that against the real bytes.

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Hash with a per-service salt so the same token on two deployments doesn't
/// produce the same row, and a stolen dump can't be checked against a candidate
/// list without also stealing the salt.
pub fn salted_hash(salt: &str, value: &str) -> String {
    let mut h = Sha256::new();
    h.update(salt.as_bytes());
    h.update(b"\x00");
    h.update(value.as_bytes());
    format!("{:x}", h.finalize())
}

#[derive(Clone)]
pub struct Store {
    inner: Arc<Mutex<Connection>>,
    salt: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PairRow {
    pub rendezvous_id: String,
    pub apns_token_hash: Option<String>,
    pub wake_secret_hash: Option<String>,
    pub last_seen_at: i64,
}

impl Store {
    pub fn open(path: &Path, salt: &str) -> Result<Store> {
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)?;
            }
        }
        Store::from_conn(Connection::open(path)?, salt)
    }

    pub fn in_memory(salt: &str) -> Result<Store> {
        Store::from_conn(Connection::open_in_memory()?, salt)
    }

    fn from_conn(conn: Connection, salt: &str) -> Result<Store> {
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        conn.execute_batch(SCHEMA)?;
        Ok(Store {
            inner: Arc::new(Mutex::new(conn)),
            salt: salt.to_string(),
        })
    }

    pub fn touch(&self, rendezvous_id: &str, now: i64) -> Result<()> {
        let c = self.inner.lock().unwrap();
        c.execute(
            "INSERT INTO pair(rendezvous_id, last_seen_at) VALUES (?1, ?2)
             ON CONFLICT(rendezvous_id) DO UPDATE SET last_seen_at = excluded.last_seen_at",
            params![rendezvous_id, now],
        )?;
        Ok(())
    }

    /// Register the device token for wake pushes, plus the per-pair secret that
    /// authenticates `/wake`. Both are stored hashed.
    pub fn register_push(
        &self,
        rendezvous_id: &str,
        apns_token: &str,
        wake_secret: &str,
        now: i64,
    ) -> Result<()> {
        let c = self.inner.lock().unwrap();
        c.execute(
            "INSERT INTO pair(rendezvous_id, apns_token_hash, wake_secret_hash, last_seen_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(rendezvous_id) DO UPDATE SET
               apns_token_hash = excluded.apns_token_hash,
               wake_secret_hash = excluded.wake_secret_hash,
               last_seen_at = excluded.last_seen_at",
            params![
                rendezvous_id,
                salted_hash(&self.salt, apns_token),
                salted_hash(&self.salt, wake_secret),
                now
            ],
        )?;
        Ok(())
    }

    /// Constant-time check that this caller holds the pair's wake secret.
    pub fn wake_authorised(&self, rendezvous_id: &str, presented_secret: &str) -> Result<bool> {
        use subtle::ConstantTimeEq;
        let c = self.inner.lock().unwrap();
        let stored: Option<Option<String>> = c
            .query_row(
                "SELECT wake_secret_hash FROM pair WHERE rendezvous_id = ?1",
                params![rendezvous_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(Some(stored)) = stored else {
            return Ok(false);
        };
        let presented = salted_hash(&self.salt, presented_secret);
        Ok(bool::from(presented.as_bytes().ct_eq(stored.as_bytes())))
    }

    pub fn has_push_registration(&self, rendezvous_id: &str) -> Result<bool> {
        let c = self.inner.lock().unwrap();
        let row: Option<Option<String>> = c
            .query_row(
                "SELECT apns_token_hash FROM pair WHERE rendezvous_id = ?1",
                params![rendezvous_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(matches!(row, Some(Some(_))))
    }

    /// Forget a pair entirely — the client unpairing must be able to erase it.
    pub fn forget(&self, rendezvous_id: &str) -> Result<bool> {
        let c = self.inner.lock().unwrap();
        Ok(c.execute(
            "DELETE FROM pair WHERE rendezvous_id = ?1",
            params![rendezvous_id],
        )? > 0)
    }

    /// Drop rows nobody has touched in a long time.
    pub fn prune(&self, older_than: i64) -> Result<usize> {
        let c = self.inner.lock().unwrap();
        Ok(c.execute(
            "DELETE FROM pair WHERE last_seen_at < ?1",
            params![older_than],
        )?)
    }

    pub fn count(&self) -> Result<i64> {
        let c = self.inner.lock().unwrap();
        Ok(c.query_row("SELECT COUNT(*) FROM pair", [], |r| r.get(0))?)
    }

    /// Every row, exactly as stored. Exists for the RDV-4 test: an operator who
    /// reads the whole database sees precisely this and nothing more.
    pub fn dump(&self) -> Result<Vec<PairRow>> {
        let c = self.inner.lock().unwrap();
        let mut st = c.prepare(
            "SELECT rendezvous_id, apns_token_hash, wake_secret_hash, last_seen_at
             FROM pair ORDER BY rendezvous_id",
        )?;
        let rows = st.query_map([], |r| {
            Ok(PairRow {
                rendezvous_id: r.get(0)?,
                apns_token_hash: r.get(1)?,
                wake_secret_hash: r.get(2)?,
                last_seen_at: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The table names this database has. Used by the RDV-4 test to prove nobody
    /// quietly added a second table.
    pub fn table_names(&self) -> Result<Vec<String>> {
        let c = self.inner.lock().unwrap();
        let mut st = c.prepare(
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'
             ORDER BY name",
        )?;
        let rows = st.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<String>>>()?)
    }
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS pair (
  rendezvous_id    TEXT PRIMARY KEY,
  apns_token_hash  TEXT,
  wake_secret_hash TEXT,
  last_seen_at     INTEGER NOT NULL
);
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Store {
        Store::in_memory("test-salt").unwrap()
    }

    #[test]
    fn touching_a_pair_creates_exactly_one_row() {
        let s = store();
        s.touch("rdv-abc", 1_000).unwrap();
        s.touch("rdv-abc", 2_000).unwrap();
        assert_eq!(s.count().unwrap(), 1);
        assert_eq!(s.dump().unwrap()[0].last_seen_at, 2_000);
    }

    #[test]
    fn the_push_token_is_never_stored_in_the_clear() {
        let s = store();
        s.register_push("rdv-abc", "APNS-TOKEN-0123456789", "wake-secret", 1_000)
            .unwrap();
        let row = &s.dump().unwrap()[0];
        let stored = format!("{row:?}");
        assert!(!stored.contains("APNS-TOKEN-0123456789"));
        assert!(!stored.contains("wake-secret"));
        assert_eq!(
            row.apns_token_hash.as_ref().unwrap().len(),
            64,
            "a sha256 hex digest"
        );
    }

    #[test]
    fn the_same_token_hashes_differently_under_a_different_salt() {
        let a = Store::in_memory("salt-a").unwrap();
        let b = Store::in_memory("salt-b").unwrap();
        a.register_push("rdv", "token", "secret", 1).unwrap();
        b.register_push("rdv", "token", "secret", 1).unwrap();
        assert_ne!(
            a.dump().unwrap()[0].apns_token_hash,
            b.dump().unwrap()[0].apns_token_hash,
            "two deployments must not produce matching rows for the same device"
        );
    }

    #[test]
    fn only_the_holder_of_the_wake_secret_can_wake_a_pair() {
        let s = store();
        s.register_push("rdv-abc", "token", "the-secret", 1_000)
            .unwrap();
        assert!(s.wake_authorised("rdv-abc", "the-secret").unwrap());
        assert!(!s.wake_authorised("rdv-abc", "not-the-secret").unwrap());
        assert!(!s.wake_authorised("rdv-other", "the-secret").unwrap());
    }

    #[test]
    fn a_pair_with_no_registration_cannot_be_woken() {
        let s = store();
        s.touch("rdv-abc", 1_000).unwrap();
        assert!(!s.wake_authorised("rdv-abc", "anything").unwrap());
        assert!(!s.has_push_registration("rdv-abc").unwrap());
    }

    #[test]
    fn a_pair_can_be_forgotten_completely() {
        let s = store();
        s.register_push("rdv-abc", "token", "secret", 1_000)
            .unwrap();
        assert!(s.forget("rdv-abc").unwrap());
        assert_eq!(s.count().unwrap(), 0);
        assert!(!s.forget("rdv-abc").unwrap());
    }

    #[test]
    fn stale_rows_are_pruned() {
        let s = store();
        s.touch("old", 1_000).unwrap();
        s.touch("new", 100_000).unwrap();
        assert_eq!(s.prune(50_000).unwrap(), 1);
        assert_eq!(s.dump().unwrap()[0].rendezvous_id, "new");
    }

    /// RDV-4, at the storage layer. The service-level version lives in
    /// `tests/zero_knowledge.rs` and drives real traffic through first.
    #[test]
    fn rdv4_a_full_dump_holds_no_readable_secrets() {
        let s = store();
        s.register_push("rdv-opaque-id", "APNS-abc123", "wake-xyz", 1_000)
            .unwrap();
        s.touch("rdv-opaque-id", 2_000).unwrap();

        assert_eq!(
            s.table_names().unwrap(),
            vec!["pair".to_string()],
            "one table only; a new table is a new place for state to hide"
        );

        let dump = format!("{:?}", s.dump().unwrap());
        for forbidden in [
            "APNS-abc123",    // push token
            "wake-xyz",       // per-pair secret
            "cpu.temp",       // telemetry
            "pi5-livingroom", // hostname
            "BEGIN",          // key material
        ] {
            assert!(
                !dump.contains(forbidden),
                "the store leaked {forbidden:?}: {dump}"
            );
        }
    }
}
