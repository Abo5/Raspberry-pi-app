//! Agent identity: the static keypair, the fingerprint derived from it, the set
//! of trusted devices, and the pairing offer (planning/05-AGENT.md §7,
//! planning/09-SECURITY.md §2–3).
//!
//! This is the thing the whole trust model rests on. Three rules shape it:
//!
//! * **The private key never leaves this file's directory.** It is written `0600`
//!   before anything is written into it, and a key file with looser permissions is
//!   refused rather than used.
//! * **The fingerprint is derived, never invented.** It is a hash of the static
//!   public key, rendered exactly as `client/src/lib/fingerprint.ts` renders it —
//!   hex in groups of four plus six words — so the two screens the user compares
//!   during pairing cannot disagree by construction.
//! * **Pairing is refused when the clock is wrong** (TC-1). An expiry is
//!   meaningless on a Pi that booted thinking it is 1970.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::store::now_ms;

/// The same wordlist as the client, in the same order. If these ever diverge the
/// two ends show different words for the same key and the ceremony is worthless.
pub const WORDS: [&str; 32] = [
    "anchor", "velvet", "piston", "marina", "cobalt", "thistle", "lantern", "quartz", "meadow",
    "harbor", "ember", "walnut", "falcon", "ingot", "juniper", "krypton", "lagoon", "magnet",
    "nickel", "orchid", "pebble", "quiver", "russet", "saffron", "timber", "umbra", "vertex",
    "willow", "xenon", "yarrow", "zephyr", "basalt",
];

/// How long a pairing offer stays valid (spec §3.6).
pub const PAIRING_TTL_MS: i64 = 10 * 60 * 1000;

/// A device the Agent will accept a session from.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TrustedDevice {
    /// The device's Noise static public key, base64.
    pub public_key: String,
    pub name: String,
    pub paired_at: i64,
    pub last_seen: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct TrustFile {
    #[serde(default)]
    devices: Vec<TrustedDevice>,
}

/// The Agent's long-term identity.
#[derive(Clone)]
pub struct Identity {
    private_key: Vec<u8>,
    public_key: Vec<u8>,
    dir: PathBuf,
}

/// Written by hand, not derived: a derived `Debug` would print the private key
/// into the first log line or panic message that touched it.
impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Identity")
            .field("public_key", &self.public_key_b64())
            .field("fingerprint", &self.fingerprint_hex())
            .field("private_key", &"<redacted>")
            .finish()
    }
}

impl Identity {
    /// Load the keypair, generating one on first run.
    pub fn load_or_create(dir: &Path) -> Result<Identity> {
        std::fs::create_dir_all(dir)?;
        let key_path = dir.join("identity.key");

        if key_path.exists() {
            check_permissions(&key_path)?;
            let encoded = std::fs::read_to_string(&key_path)?;
            let private_key = b64_decode(encoded.trim())
                .context("identity.key is not valid base64 — refusing to guess at it")?;
            if private_key.len() != 32 {
                anyhow::bail!(
                    "identity.key is {} bytes, expected 32 — refusing to use it",
                    private_key.len()
                );
            }
            let public_key = crate::noise::public_from_private(&private_key)?;
            return Ok(Identity {
                private_key,
                public_key,
                dir: dir.to_path_buf(),
            });
        }

        let (private_key, public_key) = crate::noise::generate_keypair()?;
        // Create with 0600 *before* writing, so the key is never briefly readable.
        write_private(&key_path, &b64_encode(&private_key))?;
        tracing::info!("generated a new Agent identity at {}", key_path.display());
        Ok(Identity {
            private_key,
            public_key,
            dir: dir.to_path_buf(),
        })
    }

    pub fn private_key(&self) -> &[u8] {
        &self.private_key
    }

    pub fn public_key(&self) -> &[u8] {
        &self.public_key
    }

    pub fn public_key_b64(&self) -> String {
        b64_encode(&self.public_key)
    }

    /// 32 uppercase hex characters, derived from the static public key.
    pub fn fingerprint_hex(&self) -> String {
        fingerprint_hex(&self.public_key)
    }

    /// The six words the user reads aloud, matching the client's rendering.
    pub fn fingerprint_words(&self) -> Vec<String> {
        words_from_hex(&self.fingerprint_hex())
    }

    fn trust_path(&self) -> PathBuf {
        self.dir.join("trusted-devices.json")
    }

    pub fn trusted_devices(&self) -> Result<Vec<TrustedDevice>> {
        let path = self.trust_path();
        if !path.exists() {
            return Ok(vec![]);
        }
        let text = std::fs::read_to_string(&path)?;
        let file: TrustFile = serde_json::from_str(&text)
            .with_context(|| format!("{} is not valid JSON", path.display()))?;
        Ok(file.devices)
    }

    /// Trust a device key. Re-pairing the same key updates its name rather than
    /// adding a duplicate.
    pub fn trust_device(&self, public_key_b64: &str, name: &str) -> Result<()> {
        let mut devices = self.trusted_devices()?;
        let now = now_ms();
        if let Some(existing) = devices.iter_mut().find(|d| d.public_key == public_key_b64) {
            existing.name = name.to_string();
            existing.paired_at = now;
        } else {
            devices.push(TrustedDevice {
                public_key: public_key_b64.to_string(),
                name: name.to_string(),
                paired_at: now,
                last_seen: None,
            });
        }
        self.write_trust(&devices)
    }

    pub fn revoke_device(&self, public_key_b64: &str) -> Result<bool> {
        let mut devices = self.trusted_devices()?;
        let before = devices.len();
        devices.retain(|d| d.public_key != public_key_b64);
        let removed = devices.len() != before;
        if removed {
            self.write_trust(&devices)?;
        }
        Ok(removed)
    }

    pub fn is_trusted(&self, public_key_b64: &str) -> Result<bool> {
        Ok(self
            .trusted_devices()?
            .iter()
            .any(|d| d.public_key == public_key_b64))
    }

    pub fn mark_seen(&self, public_key_b64: &str) -> Result<()> {
        let mut devices = self.trusted_devices()?;
        if let Some(d) = devices.iter_mut().find(|d| d.public_key == public_key_b64) {
            d.last_seen = Some(now_ms());
            self.write_trust(&devices)?;
        }
        Ok(())
    }

    fn write_trust(&self, devices: &[TrustedDevice]) -> Result<()> {
        let text = serde_json::to_string_pretty(&TrustFile {
            devices: devices.to_vec(),
        })?;
        write_private(&self.trust_path(), &text)
    }

    /// The payload the pairing QR carries (spec §7).
    pub fn pairing_offer(&self, connection_hint: &str, now: i64) -> Result<PairingOffer> {
        if !clock_is_plausible(now) {
            anyhow::bail!(
                "the Pi's clock is not set (it reads {}). Pairing is refused until NTP has synced, \
                 because an expiry means nothing on a wrong clock.",
                now
            );
        }
        Ok(PairingOffer {
            agent_static_pubkey: self.public_key_b64(),
            connection_hint: connection_hint.to_string(),
            pairing_nonce: random_nonce(),
            expires_at: now + PAIRING_TTL_MS,
            fingerprint_hex: self.fingerprint_hex(),
            fingerprint_words: self.fingerprint_words(),
        })
    }
}

/// What the QR encodes.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PairingOffer {
    pub agent_static_pubkey: String,
    pub connection_hint: String,
    pub pairing_nonce: String,
    pub expires_at: i64,
    /// Carried so the client can show the words before completing a handshake.
    /// It is **not** trusted from here — the client re-derives it from the key it
    /// actually completed a handshake with, and compares.
    pub fingerprint_hex: String,
    pub fingerprint_words: Vec<String>,
}

impl PairingOffer {
    pub fn is_expired(&self, now: i64) -> bool {
        now >= self.expires_at
    }
}

/// `SHA-256(public key)`, first 16 bytes, uppercase hex — 32 characters, which is
/// what the client's `hexGroups` and `wordsFromHex` expect.
pub fn fingerprint_hex(public_key: &[u8]) -> String {
    let digest = Sha256::digest(public_key);
    digest[..16]
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<String>()
}

/// Port of the client's `wordsFromHex`: six words, one per leading hex byte.
pub fn words_from_hex(hex: &str) -> Vec<String> {
    (0..6)
        .map(|i| {
            let byte = hex
                .get(i * 2..i * 2 + 2)
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                .unwrap_or(0);
            WORDS[byte as usize % WORDS.len()].to_string()
        })
        .collect()
}

/// A clock that plausibly reflects reality. Anything before 2024 means NTP hasn't
/// run yet (TC-1).
pub fn clock_is_plausible(now_ms: i64) -> bool {
    const JAN_2024: i64 = 1_704_067_200_000;
    now_ms > JAN_2024
}

// ------------------------------------------------------------------- helpers

fn random_nonce() -> String {
    use rand::Rng;
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill(&mut bytes);
    b64_encode(&bytes)
}

/// Write a secret: create it `0600` first, then fill it.
fn write_private(path: &Path, contents: &str) -> Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    f.write_all(contents.as_bytes())?;
    // An existing file keeps its old mode, so set it explicitly too.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Refuse a private key that other users can read. Being loud beats being usable.
fn check_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)?.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            anyhow::bail!(
                "{} is mode {:o}: it is readable by other users. Fix it with \
                 `chmod 600 {}` — the Agent will not use a private key anyone can read.",
                path.display(),
                mode,
                path.display()
            );
        }
    }
    Ok(())
}

// A tiny base64, so identity has no extra dependency for one encoding.
const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64_encode(bytes: &[u8]) -> String {
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

pub fn b64_decode(text: &str) -> Result<Vec<u8>> {
    let mut lookup = BTreeMap::new();
    for (i, c) in B64.iter().enumerate() {
        lookup.insert(*c, i as u32);
    }
    let cleaned: Vec<u8> = text
        .bytes()
        .filter(|c| !c.is_ascii_whitespace() && *c != b'=')
        .collect();
    let mut out = Vec::with_capacity(cleaned.len() * 3 / 4);
    for chunk in cleaned.chunks(4) {
        let mut n = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            let v = *lookup
                .get(c)
                .ok_or_else(|| anyhow::anyhow!("invalid base64 character"))?;
            n |= v << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> (Identity, tempdir::TempDir) {
        let dir = tempdir::TempDir::new("identity-test").unwrap();
        let id = Identity::load_or_create(dir.path()).unwrap();
        (id, dir)
    }

    #[test]
    fn a_keypair_is_generated_once_and_then_reused() {
        let dir = tempdir::TempDir::new("identity-test").unwrap();
        let first = Identity::load_or_create(dir.path()).unwrap();
        let second = Identity::load_or_create(dir.path()).unwrap();
        assert_eq!(
            first.public_key(),
            second.public_key(),
            "the Pi's identity must survive a restart, or every phone unpairs itself"
        );
        assert_eq!(first.public_key().len(), 32);
    }

    #[test]
    fn the_private_key_is_written_unreadable_to_anyone_else() {
        let (_id, dir) = identity();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("identity.key"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "got {mode:o}");
        }
    }

    #[test]
    fn a_world_readable_key_is_refused_rather_than_used() {
        let dir = tempdir::TempDir::new("identity-test").unwrap();
        Identity::load_or_create(dir.path()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.path().join("identity.key");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let err = Identity::load_or_create(dir.path())
                .unwrap_err()
                .to_string();
            assert!(err.contains("readable by other users"), "got: {err}");
            assert!(err.contains("chmod 600"), "it should say how to fix it");
        }
    }

    #[test]
    fn debugging_an_identity_never_prints_the_private_key() {
        let (id, _dir) = identity();
        let printed = format!("{id:?}");
        assert!(printed.contains("<redacted>"));
        assert!(
            !printed.contains(&b64_encode(id.private_key())),
            "a log line or panic message must not leak the key"
        );
    }

    #[test]
    fn a_corrupt_key_file_is_an_error_not_a_new_identity() {
        let dir = tempdir::TempDir::new("identity-test").unwrap();
        Identity::load_or_create(dir.path()).unwrap();
        write_private(&dir.path().join("identity.key"), "not base64 at all!!").unwrap();
        // Silently regenerating would unpair every phone without saying so.
        assert!(Identity::load_or_create(dir.path()).is_err());
    }

    #[test]
    fn a_wrong_length_key_is_refused() {
        let dir = tempdir::TempDir::new("identity-test").unwrap();
        write_private(&dir.path().join("identity.key"), &b64_encode(b"tooshort")).unwrap();
        let err = Identity::load_or_create(dir.path())
            .unwrap_err()
            .to_string();
        assert!(err.contains("expected 32"), "got: {err}");
    }

    // --- fingerprint: must agree with the client, exactly ---

    #[test]
    fn the_fingerprint_is_32_uppercase_hex_characters() {
        let (id, _dir) = identity();
        let hex = id.fingerprint_hex();
        assert_eq!(hex.len(), 32);
        assert!(hex
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_lowercase()));
    }

    #[test]
    fn the_fingerprint_is_a_function_of_the_key_and_nothing_else() {
        // Known vector: SHA-256 of 32 zero bytes.
        let hex = fingerprint_hex(&[0u8; 32]);
        assert_eq!(hex, "66687AADF862BD776C8FC18B8E9F8E20");
        // Deterministic, and different for a different key.
        assert_eq!(hex, fingerprint_hex(&[0u8; 32]));
        assert_ne!(hex, fingerprint_hex(&[1u8; 32]));
    }

    #[test]
    fn the_six_words_match_the_clients_algorithm() {
        // Mirrors client/src/__tests__/fingerprint.test.ts.
        let words = words_from_hex("9F2C4A81D30E77B51CE488026BAFD915");
        assert_eq!(words.len(), 6);
        // 0x9F=159 %32=31 → basalt; 0x2C=44 %32=12 → falcon; 0x4A=74 %32=10 → ember;
        // 0x81=129 %32=1 → velvet; 0xD3=211 %32=19 → orchid; 0x0E=14 %32=14 → juniper.
        assert_eq!(
            words,
            vec!["basalt", "falcon", "ember", "velvet", "orchid", "juniper"]
        );
    }

    #[test]
    fn different_keys_give_different_words() {
        assert_ne!(
            words_from_hex(&fingerprint_hex(&[0u8; 32])),
            words_from_hex(&fingerprint_hex(&[1u8; 32]))
        );
    }

    // --- trusted devices ---

    #[test]
    fn a_device_can_be_trusted_listed_and_revoked() {
        let (id, _dir) = identity();
        assert!(id.trusted_devices().unwrap().is_empty());
        assert!(!id.is_trusted("AAAA").unwrap());

        id.trust_device("AAAA", "Panda's iPhone").unwrap();
        assert!(id.is_trusted("AAAA").unwrap());
        assert_eq!(id.trusted_devices().unwrap()[0].name, "Panda's iPhone");

        assert!(id.revoke_device("AAAA").unwrap());
        assert!(!id.is_trusted("AAAA").unwrap());
        assert!(
            !id.revoke_device("AAAA").unwrap(),
            "revoking twice is not an error"
        );
    }

    #[test]
    fn re_pairing_the_same_key_updates_it_rather_than_duplicating() {
        let (id, _dir) = identity();
        id.trust_device("AAAA", "old name").unwrap();
        id.trust_device("AAAA", "new name").unwrap();
        let devices = id.trusted_devices().unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].name, "new name");
    }

    #[test]
    fn the_trust_list_survives_a_restart() {
        let dir = tempdir::TempDir::new("identity-test").unwrap();
        Identity::load_or_create(dir.path())
            .unwrap()
            .trust_device("AAAA", "phone")
            .unwrap();
        let reloaded = Identity::load_or_create(dir.path()).unwrap();
        assert!(reloaded.is_trusted("AAAA").unwrap());
    }

    #[test]
    fn the_trust_file_is_not_world_readable_either() {
        let (id, dir) = identity();
        id.trust_device("AAAA", "phone").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("trusted-devices.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    // --- pairing offer ---

    #[test]
    fn a_pairing_offer_carries_the_key_and_expires() {
        let (id, _dir) = identity();
        let now = 1_800_000_000_000;
        let offer = id.pairing_offer("192.168.1.42:8443", now).unwrap();
        assert_eq!(offer.agent_static_pubkey, id.public_key_b64());
        assert_eq!(offer.fingerprint_hex, id.fingerprint_hex());
        assert_eq!(offer.expires_at, now + PAIRING_TTL_MS);
        assert!(!offer.is_expired(now));
        assert!(!offer.is_expired(now + PAIRING_TTL_MS - 1));
        assert!(offer.is_expired(now + PAIRING_TTL_MS));
    }

    #[test]
    fn two_offers_use_different_nonces() {
        let (id, _dir) = identity();
        let now = 1_800_000_000_000;
        assert_ne!(
            id.pairing_offer("hint", now).unwrap().pairing_nonce,
            id.pairing_offer("hint", now).unwrap().pairing_nonce
        );
    }

    #[test]
    fn pairing_is_refused_until_the_clock_is_set() {
        let (id, _dir) = identity();
        // A Pi that booted with no RTC and no network reads ~1970.
        let err = id.pairing_offer("hint", 1_000).unwrap_err().to_string();
        assert!(err.contains("clock"), "got: {err}");
        assert!(!clock_is_plausible(1_000));
        assert!(clock_is_plausible(1_800_000_000_000));
    }

    // --- base64 ---

    #[test]
    fn base64_round_trips_every_length() {
        for len in 0..40usize {
            let bytes: Vec<u8> = (0..len).map(|i| (i * 7 % 256) as u8).collect();
            let encoded = b64_encode(&bytes);
            assert_eq!(b64_decode(&encoded).unwrap(), bytes, "at length {len}");
        }
    }

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(b64_encode(b"hello"), "aGVsbG8=");
        assert_eq!(b64_decode("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(b64_encode(&[255u8, 254, 253]), "//79");
    }

    #[test]
    fn invalid_base64_is_rejected() {
        assert!(b64_decode("not valid!").is_err());
    }
}
