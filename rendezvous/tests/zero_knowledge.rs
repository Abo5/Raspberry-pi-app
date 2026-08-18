//! **RDV-4**, the test the spec makes mandatory: run a realistic session through
//! the service — signalling, a relayed shell-and-telemetry conversation, a push
//! registration and a wake — and then dump the entire database and assert that an
//! operator who reads it learns nothing.
//!
//! This is written to *try to break the property*. The traffic deliberately
//! carries the exact things that must never surface: hostnames, key material,
//! telemetry values, alert text, shell output, and the push token itself.

use raspberry_rendezvous::broker::{Broker, Egress, Limits, Outbound, Role};
use raspberry_rendezvous::push::{NullPusher, Pusher};
use raspberry_rendezvous::store::Store;
use tokio::sync::mpsc;

/// Everything that must never be readable in the store or in a metrics response.
const SECRETS: &[&str] = &[
    "pi5-livingroom",                   // hostname
    "APNS-DEVICE-TOKEN-a1b2c3d4e5f6",   // push token
    "wake-secret-do-not-store-me-1234", // per-pair wake secret
    "cpu.temp_c",                       // telemetry series key
    "81.4",                             // a telemetry value
    "SoC temperature above 75.0",       // alert text
    "-----BEGIN PRIVATE KEY-----",      // key material
    "root@pi5:~#",                      // shell output
    "AAAA-BBBB-CCCC-DDDD",              // fingerprint-shaped string
];

fn peer() -> (
    mpsc::UnboundedSender<Egress>,
    mpsc::UnboundedReceiver<Egress>,
) {
    mpsc::unbounded_channel()
}

/// A full session: both ends register, exchange signalling, fall back to the
/// relay, and push a conversation through it.
fn run_a_realistic_session(broker: &Broker, store: &Store, rendezvous_id: &str) {
    let (tx_a, mut rx_a) = peer();
    let (tx_c, mut rx_c) = peer();
    broker.register(rendezvous_id, Role::Agent, tx_a).unwrap();
    broker.register(rendezvous_id, Role::Client, tx_c).unwrap();
    store.touch(rendezvous_id, 1_000).unwrap();

    // Signalling, carrying things a curious operator would love to keep.
    broker
        .route_control(
            rendezvous_id,
            Role::Agent,
            Outbound::Offer {
                sdp: serde_json::json!({
                    "sdp": "v=0\r\no=- 0 0 IN IP4 pi5-livingroom\r\n",
                    "key": "-----BEGIN PRIVATE KEY-----",
                }),
            },
        )
        .unwrap();
    broker
        .route_control(
            rendezvous_id,
            Role::Client,
            Outbound::Answer {
                sdp: serde_json::json!({ "fingerprint": "AAAA-BBBB-CCCC-DDDD" }),
            },
        )
        .unwrap();
    broker
        .route_control(
            rendezvous_id,
            Role::Agent,
            Outbound::Ice {
                candidate: serde_json::json!({ "candidate": "host 192.168.1.42 pi5-livingroom" }),
            },
        )
        .unwrap();

    // No direct path: relay.
    broker.request_relay(rendezvous_id, Role::Agent).unwrap();
    broker.request_relay(rendezvous_id, Role::Client).unwrap();

    // A conversation. In the real system these are Noise ciphertexts; here they
    // are plaintext *on purpose*, so that if the service kept a copy anywhere the
    // assertions below would find it.
    for payload in [
        br#"{"cpu.temp_c":81.4,"host":"pi5-livingroom"}"#.to_vec(),
        b"SoC temperature above 75.0 \xc2\xb0C".to_vec(),
        b"root@pi5:~# cat /etc/shadow".to_vec(),
        b"-----BEGIN PRIVATE KEY-----".to_vec(),
    ] {
        broker.relay(rendezvous_id, Role::Agent, payload).unwrap();
    }
    broker
        .relay(rendezvous_id, Role::Client, b"AAAA-BBBB-CCCC-DDDD".to_vec())
        .unwrap();

    // Drain so the channels don't hold the only copies.
    while rx_a.try_recv().is_ok() {}
    while rx_c.try_recv().is_ok() {}
}

#[tokio::test]
async fn rdv4_a_full_dump_of_the_store_reveals_nothing() {
    let dir = tempdir::TempDir::new("rdv-zk").unwrap();
    let db = dir.path().join("rendezvous.db");
    let store = Store::open(&db, "deployment-salt").unwrap();
    let broker = Broker::new(Limits::default());
    let pusher = NullPusher::default();

    let rendezvous_id = "rdv-7f3a91c4e8b20d16";
    run_a_realistic_session(&broker, &store, rendezvous_id);

    store
        .register_push(
            rendezvous_id,
            "APNS-DEVICE-TOKEN-a1b2c3d4e5f6",
            "wake-secret-do-not-store-me-1234",
            2_000,
        )
        .unwrap();
    assert!(store
        .wake_authorised(rendezvous_id, "wake-secret-do-not-store-me-1234")
        .unwrap());
    pusher.wake(rendezvous_id).await.unwrap();

    // 1) Exactly one table. A second table is a second place for state to hide.
    assert_eq!(
        store.table_names().unwrap(),
        vec!["pair".to_string()],
        "the permitted-state table is the only table"
    );

    // 2) The structured dump holds none of the secrets.
    let dump = format!("{:?}", store.dump().unwrap());
    for secret in SECRETS {
        assert!(!dump.contains(secret), "the dump leaked {secret:?}\n{dump}");
    }

    // 3) And neither do the raw bytes on disk — the strongest form of the claim,
    //    since it catches anything SQLite kept that the query layer doesn't show.
    drop(store);
    let mut bytes = std::fs::read(&db).unwrap_or_default();
    for suffix in ["-wal", "-shm"] {
        let side = db.with_file_name(format!(
            "{}{suffix}",
            db.file_name().unwrap().to_string_lossy()
        ));
        if let Ok(mut extra) = std::fs::read(&side) {
            bytes.append(&mut extra);
        }
    }
    assert!(!bytes.is_empty(), "the database file should exist");
    let on_disk = String::from_utf8_lossy(&bytes);
    for secret in SECRETS {
        assert!(
            !on_disk.contains(secret),
            "the database file on disk leaked {secret:?}"
        );
    }

    // 4) What an operator *does* learn, stated exactly. If this list ever grows,
    //    the spec's §3 table and this assertion must change together.
    let rows = Store::open(&db, "deployment-salt").unwrap().dump().unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.rendezvous_id, rendezvous_id, "an opaque routing id");
    assert_eq!(row.apns_token_hash.as_ref().unwrap().len(), 64, "a hash");
    assert_eq!(row.wake_secret_hash.as_ref().unwrap().len(), 64, "a hash");
    assert!(row.last_seen_at > 0, "a coarse timestamp");
}

#[tokio::test]
async fn relayed_bytes_are_forwarded_unchanged_and_only_counted() {
    let broker = Broker::new(Limits::default());
    let (tx_a, _rx_a) = peer();
    let (tx_c, mut rx_c) = peer();
    broker
        .register("rdv-opaque-00001", Role::Agent, tx_a)
        .unwrap();
    broker
        .register("rdv-opaque-00001", Role::Client, tx_c)
        .unwrap();
    broker
        .request_relay("rdv-opaque-00001", Role::Agent)
        .unwrap();
    broker
        .request_relay("rdv-opaque-00001", Role::Client)
        .unwrap();
    while rx_c.try_recv().is_ok() {}

    // Every byte value, so nothing can be quietly re-encoded or truncated.
    let frame: Vec<u8> = (0u8..=255).collect();
    broker
        .relay("rdv-opaque-00001", Role::Agent, frame.clone())
        .unwrap();

    match rx_c.try_recv().unwrap() {
        Egress::Frame(got) => assert_eq!(got, frame, "relayed bytes must be identical"),
        other => panic!("expected a frame, got {other:?}"),
    }
    assert_eq!(broker.relayed_bytes(), 256, "counted, not kept");
}

#[tokio::test]
async fn a_wake_cannot_carry_content_and_needs_the_pair_secret() {
    let store = Store::in_memory("salt").unwrap();
    let pusher = NullPusher::default();
    store
        .register_push("rdv-abcdefgh", "token", "wake-secret-1234567890", 1)
        .unwrap();

    // The wrong secret gets nowhere.
    assert!(!store.wake_authorised("rdv-abcdefgh", "guess").unwrap());
    // An unregistered pair gets nowhere either — same answer, so /wake can't be
    // used to discover which ids exist.
    assert!(!store.wake_authorised("rdv-unknown1", "guess").unwrap());

    assert!(store
        .wake_authorised("rdv-abcdefgh", "wake-secret-1234567890")
        .unwrap());
    pusher.wake("rdv-abcdefgh").await.unwrap();
    assert_eq!(pusher.sent_count(), 1);
    // The only thing that crossed into the pusher is the pair id.
    assert_eq!(pusher.last.lock().unwrap().as_slice(), ["rdv-abcdefgh"]);
}
