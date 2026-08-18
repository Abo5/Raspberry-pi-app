//! The service over real WebSockets and real HTTP: two peers connect to a bound
//! port, find each other, exchange signalling, fall back to the relay, and push
//! bytes through — plus the push-registration endpoints.
//!
//! `broker.rs` tests the routing rules directly; this file proves the wire
//! format and the socket plumbing agree with them.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use raspberry_rendezvous::broker::{Broker, Limits};
use raspberry_rendezvous::push::NullPusher;
use raspberry_rendezvous::server::{now_ms, router, AppState};
use raspberry_rendezvous::store::Store;
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

struct Service {
    base: String,
    _dir: tempdir::TempDir,
}

async fn start() -> Service {
    let dir = tempdir::TempDir::new("rdv-wire").unwrap();
    let store = Store::open(&dir.path().join("rdv.db"), "wire-salt").unwrap();
    let state = AppState {
        broker: Broker::new(Limits {
            max_frame_bytes: 1024,
            ..Limits::default()
        }),
        store,
        pusher: Arc::new(NullPusher::default()),
        started_at: now_ms(),
    };
    // Port 0: let the OS pick, so tests never collide.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router(state)).await;
    });
    Service {
        base: format!("127.0.0.1:{}", addr.port()),
        _dir: dir,
    }
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(svc: &Service) -> Socket {
    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{}/ws", svc.base))
        .await
        .expect("connect");
    ws
}

async fn send(ws: &mut Socket, v: Value) {
    ws.send(Message::Text(v.to_string())).await.unwrap();
}

/// Next message, with a timeout so a hang fails loudly instead of blocking CI.
async fn next(ws: &mut Socket) -> Message {
    tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out waiting for a message")
        .expect("stream ended")
        .expect("socket error")
}

async fn next_json(ws: &mut Socket) -> Value {
    match next(ws).await {
        Message::Text(t) => serde_json::from_str(&t).unwrap(),
        other => panic!("expected JSON, got {other:?}"),
    }
}

async fn post(svc: &Service, path: &str, body: Value) -> u16 {
    // A tiny HTTP/1.1 POST, so the test needs no HTTP client dependency.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(&svc.base).await.unwrap();
    let payload = body.to_string();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        svc.base,
        payload.len()
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let head = String::from_utf8_lossy(&buf);
    head.split_whitespace().nth(1).unwrap().parse().unwrap()
}

const PAIR: &str = "rdv-wire-000001";

#[tokio::test]
async fn two_peers_find_each_other_and_the_first_is_told_it_is_alone() {
    let svc = start().await;
    let mut agent = connect(&svc).await;
    send(
        &mut agent,
        json!({"type":"register","role":"agent","rendezvous_id":PAIR}),
    )
    .await;
    let reply = next_json(&mut agent).await;
    assert_eq!(reply["type"], "registered");
    assert_eq!(reply["peer_present"], json!(false));

    let mut client = connect(&svc).await;
    send(
        &mut client,
        json!({"type":"register","role":"client","rendezvous_id":PAIR}),
    )
    .await;
    assert_eq!(next_json(&mut client).await["peer_present"], json!(true));
    // …and the agent hears that its peer arrived.
    assert_eq!(
        next_json(&mut agent).await,
        json!({"type":"peerstate","present":true})
    );
}

#[tokio::test]
async fn signalling_crosses_the_wire_verbatim() {
    let svc = start().await;
    let mut agent = connect(&svc).await;
    let mut client = connect(&svc).await;
    send(
        &mut agent,
        json!({"type":"register","role":"agent","rendezvous_id":PAIR}),
    )
    .await;
    next_json(&mut agent).await;
    send(
        &mut client,
        json!({"type":"register","role":"client","rendezvous_id":PAIR}),
    )
    .await;
    next_json(&mut client).await;
    next_json(&mut agent).await; // peerstate

    let sdp = json!({ "nested": { "deep": [1, 2, 3] }, "s": "v=0\r\no=- 0 0" });
    send(&mut agent, json!({"type":"offer","sdp": sdp})).await;
    assert_eq!(
        next_json(&mut client).await,
        json!({"type":"offer","sdp": sdp})
    );

    let candidate = json!({ "candidate": "candidate:1 1 UDP 2130706431 10.0.0.1 5000 typ host" });
    send(&mut client, json!({"type":"ice","candidate": candidate})).await;
    assert_eq!(
        next_json(&mut agent).await,
        json!({"type":"ice","candidate": candidate})
    );
}

#[tokio::test]
async fn the_relay_carries_bytes_only_after_both_ends_ask() {
    let svc = start().await;
    let mut agent = connect(&svc).await;
    let mut client = connect(&svc).await;
    send(
        &mut agent,
        json!({"type":"register","role":"agent","rendezvous_id":PAIR}),
    )
    .await;
    next_json(&mut agent).await;
    send(
        &mut client,
        json!({"type":"register","role":"client","rendezvous_id":PAIR}),
    )
    .await;
    next_json(&mut client).await;
    next_json(&mut agent).await;

    // Too early: the send is refused with a reason, not dropped.
    agent.send(Message::Binary(vec![1, 2, 3])).await.unwrap();
    let err = next_json(&mut agent).await;
    assert_eq!(err["type"], "error");
    assert_eq!(err["code"], "E-0503");

    send(&mut agent, json!({"type":"relayrequest"})).await;
    send(&mut client, json!({"type":"relayrequest"})).await;
    assert_eq!(next_json(&mut agent).await["type"], "relayready");
    assert_eq!(next_json(&mut client).await["type"], "relayready");

    // Ciphertext-shaped payload, every byte preserved.
    let frame: Vec<u8> = (0u8..=255).collect();
    agent.send(Message::Binary(frame.clone())).await.unwrap();
    match next(&mut client).await {
        Message::Binary(got) => assert_eq!(got, frame),
        other => panic!("expected binary, got {other:?}"),
    }
}

#[tokio::test]
async fn an_oversized_frame_is_refused_with_its_limit() {
    let svc = start().await;
    let mut agent = connect(&svc).await;
    let mut client = connect(&svc).await;
    send(
        &mut agent,
        json!({"type":"register","role":"agent","rendezvous_id":PAIR}),
    )
    .await;
    next_json(&mut agent).await;
    send(
        &mut client,
        json!({"type":"register","role":"client","rendezvous_id":PAIR}),
    )
    .await;
    next_json(&mut client).await;
    next_json(&mut agent).await;
    send(&mut agent, json!({"type":"relayrequest"})).await;
    send(&mut client, json!({"type":"relayrequest"})).await;
    next_json(&mut agent).await;
    next_json(&mut client).await;

    agent.send(Message::Binary(vec![0; 2048])).await.unwrap();
    let err = next_json(&mut agent).await;
    assert_eq!(err["code"], "E-0504");
    assert!(err["message"].as_str().unwrap().contains("1024"));
}

#[tokio::test]
async fn nothing_is_accepted_before_registering() {
    let svc = start().await;
    let mut ws = connect(&svc).await;
    send(&mut ws, json!({"type":"offer","sdp":{}})).await;
    assert_eq!(next_json(&mut ws).await["code"], "E-0501");

    ws.send(Message::Binary(vec![9, 9, 9])).await.unwrap();
    assert_eq!(next_json(&mut ws).await["code"], "E-0501");
}

#[tokio::test]
async fn a_malformed_message_is_answered_not_ignored() {
    let svc = start().await;
    let mut ws = connect(&svc).await;
    ws.send(Message::Text("this is not json".into()))
        .await
        .unwrap();
    assert_eq!(next_json(&mut ws).await["code"], "E-0301");
}

#[tokio::test]
async fn a_too_short_rendezvous_id_is_refused() {
    let svc = start().await;
    let mut ws = connect(&svc).await;
    send(
        &mut ws,
        json!({"type":"register","role":"agent","rendezvous_id":"short"}),
    )
    .await;
    assert_eq!(next_json(&mut ws).await["code"], "E-0506");
}

#[tokio::test]
async fn a_peer_leaving_is_announced_to_the_other_end() {
    let svc = start().await;
    let mut agent = connect(&svc).await;
    let mut client = connect(&svc).await;
    send(
        &mut agent,
        json!({"type":"register","role":"agent","rendezvous_id":PAIR}),
    )
    .await;
    next_json(&mut agent).await;
    send(
        &mut client,
        json!({"type":"register","role":"client","rendezvous_id":PAIR}),
    )
    .await;
    next_json(&mut client).await;
    next_json(&mut agent).await;

    client.close(None).await.unwrap();
    assert_eq!(
        next_json(&mut agent).await,
        json!({"type":"peerstate","present":false})
    );
}

#[tokio::test]
async fn push_registration_and_wake_are_authenticated() {
    let svc = start().await;
    let pair = "rdv-push-000001";

    // A short secret is refused outright.
    assert_eq!(
        post(
            &svc,
            "/register-push",
            json!({"rendezvousId": pair, "apnsToken": "tok", "wakeSecret": "short"})
        )
        .await,
        400
    );

    assert_eq!(
        post(
            &svc,
            "/register-push",
            json!({"rendezvousId": pair, "apnsToken": "APNS-TOKEN-XYZ", "wakeSecret": "a-proper-wake-secret"})
        )
        .await,
        204
    );

    // The wrong secret cannot wake it…
    assert_eq!(
        post(
            &svc,
            "/wake",
            json!({"rendezvousId": pair, "wakeSecret": "wrong"})
        )
        .await,
        403
    );
    // …nor can a secret aimed at an id that was never registered.
    assert_eq!(
        post(
            &svc,
            "/wake",
            json!({"rendezvousId": "rdv-never-seen", "wakeSecret": "a-proper-wake-secret"})
        )
        .await,
        403
    );
    // The right one can.
    assert_eq!(
        post(
            &svc,
            "/wake",
            json!({"rendezvousId": pair, "wakeSecret": "a-proper-wake-secret"})
        )
        .await,
        204
    );

    // And the pair can erase itself.
    assert_eq!(
        post(
            &svc,
            "/forget",
            json!({"rendezvousId": pair, "wakeSecret": "a-proper-wake-secret"})
        )
        .await,
        204
    );
    assert_eq!(
        post(
            &svc,
            "/wake",
            json!({"rendezvousId": pair, "wakeSecret": "a-proper-wake-secret"})
        )
        .await,
        403,
        "a forgotten pair can no longer be woken"
    );
}

#[tokio::test]
async fn metrics_are_counters_and_never_name_a_pair() {
    let svc = start().await;
    let mut agent = connect(&svc).await;
    send(
        &mut agent,
        json!({"type":"register","role":"agent","rendezvous_id":PAIR}),
    )
    .await;
    next_json(&mut agent).await;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(&svc.base).await.unwrap();
    stream
        .write_all(
            format!(
                "GET /metrics HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
                svc.base
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let body = String::from_utf8_lossy(&buf);

    assert!(body.contains("livePairs"));
    assert!(body.contains("relayedBytes"));
    assert!(
        !body.contains(PAIR),
        "metrics must not enumerate who is connected: {body}"
    );
}
