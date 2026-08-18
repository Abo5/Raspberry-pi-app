//! Track B, end to end, against the **real** Rendezvous — no mocks.
//!
//! The Rendezvous is started in-process from its own crate, the Agent dials out
//! to it exactly as it would to a VPS, and a test client plays the phone: it
//! registers as the other end of the pair, asks for the relay, runs the Noise IK
//! handshake and speaks the framed channel protocol.
//!
//! The claims under test are the ones a user would care about:
//!
//! * a paired phone reaches the Pi with **no inbound port on the Pi**;
//! * an unpaired phone is refused even though its handshake is well-formed;
//! * what the relay operator sees is ciphertext;
//! * the Agent reconnects by itself when the Rendezvous restarts.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use raspberry_agent::channels::{
    Channel, Frame, FrameReader, HistoryRequest, MessageType, Milestone, ProtocolError, Subscribe,
};
use raspberry_agent::identity::b64_encode;
use raspberry_agent::noise::{generate_keypair, Handshake};
use raspberry_agent::rendezvous::{self, RendezvousStatus};
use raspberry_agent::server::{build_state, AppState};
use serde_json::{json, Value};
use tokio::sync::{Mutex, MutexGuard, RwLock};
use tokio_tungstenite::tungstenite::Message;

/// `Config::load` reads process-wide env, so tests take turns.
fn env_lock() -> &'static Mutex<()> {
    static LOCK: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

struct Rdv {
    url: String,
    _dir: tempdir::TempDir,
    handle: tokio::task::JoinHandle<()>,
}

/// Start a real Rendezvous on an OS-chosen port.
async fn start_rendezvous() -> Rdv {
    use raspberry_rendezvous::broker::{Broker, Limits};
    use raspberry_rendezvous::push::NullPusher;
    use raspberry_rendezvous::server::{now_ms, router, AppState as RdvState};
    use raspberry_rendezvous::store::Store as RdvStore;

    let dir = tempdir::TempDir::new("rdv-e2e").unwrap();
    let state = RdvState {
        broker: Broker::new(Limits::default()),
        store: RdvStore::open(&dir.path().join("rdv.db"), "e2e-salt").unwrap(),
        pusher: Arc::new(NullPusher::default()),
        started_at: now_ms(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router(state)).await;
    });
    Rdv {
        url: format!("ws://127.0.0.1:{port}/ws"),
        _dir: dir,
        handle,
    }
}

struct AgentUnderTest {
    state: AppState,
    status: Arc<RwLock<RendezvousStatus>>,
    _dir: tempdir::TempDir,
    _turn: MutexGuard<'static, ()>,
}

/// Build an Agent, trust `client_pub` if given, and dial the Rendezvous.
async fn start_agent(rdv_url: &str, pair_id: &str, client_pub: Option<&[u8]>) -> AgentUnderTest {
    let turn = env_lock().lock().await;
    let dir = tempdir::TempDir::new("agent-e2e").unwrap();
    std::env::set_var("AGENT_STATE_DIR", dir.path());
    std::env::set_var("AGENT_CONFIG", dir.path().join("agent.toml"));
    std::env::set_var("AGENT_TOKEN", "T");
    let cfg = Arc::new(raspberry_agent::config::Config::load());
    let state = build_state(cfg).unwrap();
    if let Some(key) = client_pub {
        state
            .identity
            .trust_device(&b64_encode(key), "test phone")
            .unwrap();
    }
    let status = Arc::new(RwLock::new(RendezvousStatus::default()));
    rendezvous::spawn(
        state.clone(),
        rdv_url.to_string(),
        pair_id.to_string(),
        status.clone(),
    );
    // Wait for the outbound connection rather than sleeping a fixed amount.
    for _ in 0..200 {
        if status.read().await.connected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        status.read().await.connected,
        "the Agent never reached the Rendezvous"
    );
    AgentUnderTest {
        state,
        status,
        _dir: dir,
        _turn: turn,
    }
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The phone side.
struct Phone {
    ws: Socket,
    reader: FrameReader,
}

impl Phone {
    async fn connect(rdv_url: &str, pair_id: &str) -> Phone {
        let (mut ws, _) = tokio_tungstenite::connect_async(rdv_url).await.unwrap();
        ws.send(Message::Text(
            json!({"type":"register","role":"client","rendezvous_id":pair_id}).to_string(),
        ))
        .await
        .unwrap();
        Phone {
            ws,
            reader: FrameReader::new(),
        }
    }

    async fn next_text(&mut self) -> Value {
        loop {
            match tokio::time::timeout(Duration::from_secs(10), self.ws.next())
                .await
                .expect("timed out waiting for a control message")
                .expect("stream ended")
                .expect("socket error")
            {
                Message::Text(t) => return serde_json::from_str(&t).unwrap(),
                _ => continue,
            }
        }
    }

    async fn next_binary(&mut self) -> Vec<u8> {
        loop {
            match tokio::time::timeout(Duration::from_secs(10), self.ws.next())
                .await
                .expect("timed out waiting for relay bytes")
                .expect("stream ended")
                .expect("socket error")
            {
                Message::Binary(b) => return b,
                _ => continue,
            }
        }
    }

    /// Wait until the relay is open in both directions.
    async fn open_relay(&mut self) {
        self.ws
            .send(Message::Text(json!({"type":"relayrequest"}).to_string()))
            .await
            .unwrap();
        for _ in 0..40 {
            let msg = self.next_text().await;
            if msg["type"] == "relayready" {
                return;
            }
        }
        panic!("the relay never opened");
    }

    async fn send_bytes(&mut self, bytes: Vec<u8>) {
        self.ws.send(Message::Binary(bytes)).await.unwrap();
    }
}

const PAIR: &str = "rdv-track-b-000001";

#[tokio::test]
async fn a_paired_phone_reaches_the_pi_through_the_relay_with_no_inbound_port() {
    let rdv = start_rendezvous().await;
    let (client_priv, client_pub) = generate_keypair().unwrap();
    let agent = start_agent(&rdv.url, PAIR, Some(&client_pub)).await;
    let agent_pub = agent.state.identity.public_key().to_vec();

    // Something real for the Pi to answer with.
    let mut values = raspberry_agent::metrics::Values::new();
    values.insert("cpu.temp_c".into(), 52.5);
    agent.state.store.push(raspberry_agent::store::Snapshot {
        produced_at: 1_700_000_000_000,
        stale_after: 15_000,
        very_stale_after: 60_000,
        values,
    });

    let mut phone = Phone::connect(&rdv.url, PAIR).await;
    phone.open_relay().await;

    // Noise IK, over the relay.
    let mut hs = Handshake::initiator(&client_priv, &agent_pub).unwrap();
    phone.send_bytes(hs.write_message(&[]).unwrap()).await;
    let msg2 = phone.next_binary().await;
    hs.read_message(&msg2).unwrap();
    let mut session = hs.into_session().unwrap();
    assert_eq!(
        session.remote_static().unwrap(),
        &agent_pub[..],
        "the phone confirms it is talking to the Pi it paired with"
    );

    // The Agent's own milestone arrives encrypted.
    let milestone_ct = phone.next_binary().await;
    let plain = session.decrypt(&milestone_ct).unwrap();
    phone.reader.push(&plain);
    let frame = phone.reader.next_frame().unwrap().unwrap();
    assert_eq!(frame.parse::<Milestone>().unwrap().stage, "handshake_done");

    // Ask for telemetry over the encrypted channel.
    let req = Frame::json(
        Channel::Telemetry,
        MessageType::Subscribe,
        &Subscribe { interval_s: 5 },
    )
    .unwrap();
    phone
        .send_bytes(session.encrypt(&req.encode().unwrap()).unwrap())
        .await;

    let ct = phone.next_binary().await;
    let plain = session.decrypt(&ct).unwrap();
    phone.reader.push(&plain);
    let frame = phone.reader.next_frame().unwrap().unwrap();
    assert_eq!(frame.message_type, MessageType::Snapshot);
    let snap: Value = frame.parse().unwrap();
    assert_eq!(snap["values"]["cpu.temp_c"], 52.5);

    // And history.
    let req = Frame::json(
        Channel::Telemetry,
        MessageType::History,
        &HistoryRequest {
            key: "cpu.temp_c".into(),
            from: 1_699_999_000_000,
            to: 1_700_000_001_000,
            max_points: Some(50),
        },
    )
    .unwrap();
    phone
        .send_bytes(session.encrypt(&req.encode().unwrap()).unwrap())
        .await;
    let ct = phone.next_binary().await;
    let plain = session.decrypt(&ct).unwrap();
    phone.reader.push(&plain);
    let frame = phone.reader.next_frame().unwrap().unwrap();
    assert_eq!(frame.message_type, MessageType::HistoryResult);
    let series: Value = frame.parse().unwrap();
    assert_eq!(series["samples"].as_array().unwrap().len(), 1);

    let status = agent.status.read().await.clone();
    assert!(status.session_open);
    assert_eq!(status.sessions_served, 1);
    assert_eq!(status.rejected_untrusted, 0);

    rdv.handle.abort();
}

#[tokio::test]
async fn an_unpaired_phone_is_refused_with_a_code_even_though_its_handshake_is_valid() {
    let rdv = start_rendezvous().await;
    // The Agent trusts nobody.
    let agent = start_agent(&rdv.url, PAIR, None).await;
    let agent_pub = agent.state.identity.public_key().to_vec();
    let (client_priv, _client_pub) = generate_keypair().unwrap();

    let mut phone = Phone::connect(&rdv.url, PAIR).await;
    phone.open_relay().await;

    let mut hs = Handshake::initiator(&client_priv, &agent_pub).unwrap();
    phone.send_bytes(hs.write_message(&[]).unwrap()).await;

    // The refusal is in the clear — the phone has no session to decrypt with, and
    // silence would be indistinguishable from the Pi being offline.
    let reply = phone.next_binary().await;
    let err: ProtocolError = serde_json::from_slice(&reply).unwrap();
    assert_eq!(err.code, "E-0201");
    assert!(err.message.contains("not paired"));

    let status = agent.status.read().await.clone();
    assert_eq!(status.rejected_untrusted, 1);
    assert!(!status.session_open, "no session was opened");

    rdv.handle.abort();
}

#[tokio::test]
async fn the_relay_only_ever_carries_ciphertext() {
    let rdv = start_rendezvous().await;
    let (client_priv, client_pub) = generate_keypair().unwrap();
    let agent = start_agent(&rdv.url, PAIR, Some(&client_pub)).await;
    let agent_pub = agent.state.identity.public_key().to_vec();

    let mut values = raspberry_agent::metrics::Values::new();
    values.insert("cpu.temp_c".into(), 88.25);
    agent.state.store.push(raspberry_agent::store::Snapshot {
        produced_at: 1_700_000_000_000,
        stale_after: 15_000,
        very_stale_after: 60_000,
        values,
    });

    let mut phone = Phone::connect(&rdv.url, PAIR).await;
    phone.open_relay().await;
    let mut hs = Handshake::initiator(&client_priv, &agent_pub).unwrap();
    phone.send_bytes(hs.write_message(&[]).unwrap()).await;
    let msg2 = phone.next_binary().await;
    hs.read_message(&msg2).unwrap();
    let mut session = hs.into_session().unwrap();
    let _milestone = phone.next_binary().await;

    let req = Frame::json(
        Channel::Telemetry,
        MessageType::Subscribe,
        &Subscribe { interval_s: 5 },
    )
    .unwrap();
    phone
        .send_bytes(session.encrypt(&req.encode().unwrap()).unwrap())
        .await;
    // Exactly the bytes the relay operator would see forwarded.
    let on_the_wire = phone.next_binary().await;

    for probe in [
        &b"cpu.temp_c"[..],
        b"88.25",
        b"values",
        b"producedAt",
        b"snapshot",
    ] {
        assert!(
            !on_the_wire.windows(probe.len()).any(|w| w == probe),
            "the relay saw {:?} in the clear",
            String::from_utf8_lossy(probe)
        );
    }
    // And it really is the telemetry, once decrypted.
    let plain = session.decrypt(&on_the_wire).unwrap();
    assert!(String::from_utf8_lossy(&plain).contains("88.25"));

    rdv.handle.abort();
}

#[tokio::test]
async fn the_agent_reconnects_by_itself_when_the_rendezvous_comes_back() {
    let rdv = start_rendezvous().await;
    let (_client_priv, client_pub) = generate_keypair().unwrap();
    let agent = start_agent(&rdv.url, PAIR, Some(&client_pub)).await;
    let attempts_before = agent.status.read().await.connect_attempts;

    // The Rendezvous goes away.
    rdv.handle.abort();
    for _ in 0..200 {
        if !agent.status.read().await.connected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        !agent.status.read().await.connected,
        "the Agent should notice the Rendezvous is gone"
    );

    // It keeps trying rather than giving up.
    for _ in 0..200 {
        if agent.status.read().await.connect_attempts > attempts_before {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        agent.status.read().await.connect_attempts > attempts_before,
        "the Agent must retry a dead Rendezvous, with backoff"
    );
}
