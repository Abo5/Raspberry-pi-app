//! The Agent's **outbound** connection to the Rendezvous (Track B).
//!
//! This is what removes the inbound port. The Agent dials out, registers as the
//! `agent` end of its pair, and waits. When the phone appears, the two agree to
//! use the relay, run a **Noise IK** handshake over it, and from then on every
//! byte crossing the relay is ciphertext the relay cannot read.
//!
//! Order of checks on a new session, which is the security-relevant part:
//!
//! 1. The handshake must complete — an impostor holding the wrong static key
//!    cannot get past this.
//! 2. The caller's static key is read from the handshake and checked against the
//!    trusted-device set. An unknown device is refused **with a code**, and the
//!    refusal is logged, before any channel is served.
//! 3. Only then are frames dispatched.
//!
//! Not yet done, and deliberately not pretended: there is no ICE/WebRTC here, so
//! every session takes the relay path rather than trying a direct one first. That
//! costs the relay operator bandwidth and adds a hop of latency; it does not
//! affect confidentiality, since the relay only ever sees ciphertext.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::channels::{
    Channel, Frame, FrameReader, HistoryRequest, Milestone, MessageType, ProtocolError, RunAction,
    Subscribe, PROTOCOL_VERSION,
};
use crate::identity::Identity;
use crate::noise::{Handshake, Session};
use crate::server::AppState;
use crate::store::now_ms;

/// What the Rendezvous sends us, as far as we care.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum RdvInbound {
    Registered {
        #[serde(default)]
        peer_present: bool,
    },
    PeerState {
        present: bool,
    },
    RelayReady,
    Error {
        #[serde(default)]
        code: String,
        #[serde(default)]
        message: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum RdvOutbound<'a> {
    Register {
        role: &'a str,
        rendezvous_id: &'a str,
    },
    RelayRequest,
}

/// Live state of the outbound link, for `/diagnostics`.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RendezvousStatus {
    pub enabled: bool,
    pub connected: bool,
    pub peer_present: bool,
    /// True once a Noise session is established with a trusted device.
    pub session_open: bool,
    pub last_error: Option<String>,
    pub connect_attempts: u64,
    pub sessions_served: u64,
    pub rejected_untrusted: u64,
    pub last_connected_at: Option<i64>,
}

pub type SharedStatus = Arc<RwLock<RendezvousStatus>>;

/// Dial out and keep dialling. Never returns while the Agent runs.
pub fn spawn(state: AppState, url: String, rendezvous_id: String, status: SharedStatus) {
    tokio::spawn(async move {
        // Exponential backoff with a ceiling: a Rendezvous that is down must not
        // become a self-inflicted denial of service against itself.
        let mut backoff = Duration::from_secs(1);
        const MAX_BACKOFF: Duration = Duration::from_secs(60);
        loop {
            {
                let mut s = status.write().await;
                s.enabled = true;
                s.connect_attempts += 1;
            }
            match connect_once(&state, &url, &rendezvous_id, &status).await {
                Ok(()) => {
                    tracing::info!("rendezvous connection closed cleanly; reconnecting");
                    backoff = Duration::from_secs(1);
                }
                Err(e) => {
                    tracing::warn!("rendezvous connection failed: {e:#}");
                    let mut s = status.write().await;
                    s.last_error = Some(format!("{e}"));
                }
            }
            {
                let mut s = status.write().await;
                s.connected = false;
                s.peer_present = false;
                s.session_open = false;
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    });
}

async fn connect_once(
    state: &AppState,
    url: &str,
    rendezvous_id: &str,
    status: &SharedStatus,
) -> Result<()> {
    use tokio_tungstenite::tungstenite::Message;

    let (ws, _) = tokio_tungstenite::connect_async(url).await?;
    let (mut sink, mut stream) = ws.split();
    tracing::info!("connected to the rendezvous at {url}");
    {
        let mut s = status.write().await;
        s.connected = true;
        s.last_connected_at = Some(now_ms());
        s.last_error = None;
    }

    let register = serde_json::to_string(&RdvOutbound::Register {
        role: "agent",
        rendezvous_id,
    })?;
    sink.send(Message::Text(register)).await?;

    // One session at a time: a second phone must not share a Noise state.
    let mut session: Option<SessionCtx> = None;

    while let Some(msg) = stream.next().await {
        match msg? {
            Message::Text(txt) => {
                let inbound: RdvInbound = match serde_json::from_str(&txt) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                match inbound {
                    RdvInbound::Registered { peer_present } => {
                        status.write().await.peer_present = peer_present;
                        if peer_present {
                            sink.send(Message::Text(serde_json::to_string(
                                &RdvOutbound::RelayRequest,
                            )?))
                            .await?;
                        }
                    }
                    RdvInbound::PeerState { present } => {
                        status.write().await.peer_present = present;
                        if present {
                            sink.send(Message::Text(serde_json::to_string(
                                &RdvOutbound::RelayRequest,
                            )?))
                            .await?;
                        } else {
                            // The phone went away: drop the session rather than
                            // leaving keys around for whoever connects next.
                            session = None;
                            status.write().await.session_open = false;
                        }
                    }
                    RdvInbound::RelayReady => {
                        // A fresh handshake per relay session — never reuse one.
                        session = Some(SessionCtx::new(state.identity.clone()));
                        tracing::info!("relay ready; awaiting the client handshake");
                    }
                    RdvInbound::Error { code, message } => {
                        bail!("rendezvous refused us ({code}): {message}");
                    }
                    RdvInbound::Other => {}
                }
            }
            Message::Binary(bytes) => {
                let Some(ctx) = session.as_mut() else {
                    tracing::warn!("relay bytes arrived before the relay was ready; ignoring");
                    continue;
                };
                match ctx.on_relay_bytes(state, &bytes).await {
                    Ok(replies) => {
                        for reply in replies {
                            sink.send(Message::Binary(reply)).await?;
                        }
                        let open = ctx.is_open();
                        status.write().await.session_open = open;
                        if open && !ctx.counted {
                            ctx.counted = true;
                            status.write().await.sessions_served += 1;
                        }
                    }
                    Err(SessionError::Untrusted { key }) => {
                        tracing::warn!(
                            "E-0201: refused a session from an untrusted device key {key}"
                        );
                        status.write().await.rejected_untrusted += 1;
                        // Tell them why, in the clear — they cannot decrypt
                        // anything else, and silence would be indistinguishable
                        // from the Pi being down.
                        let err = serde_json::to_vec(&ProtocolError {
                            code: "E-0201".into(),
                            message: "this device is not paired with this Pi".into(),
                        })?;
                        sink.send(Message::Binary(err)).await?;
                        session = None;
                    }
                    Err(SessionError::Fatal(e)) => {
                        tracing::warn!("session failed: {e:#}");
                        session = None;
                        status.write().await.session_open = false;
                    }
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    Ok(())
}

#[derive(Debug)]
enum SessionError {
    /// The caller completed a handshake but is not a paired device.
    Untrusted { key: String },
    Fatal(anyhow::Error),
}

impl From<anyhow::Error> for SessionError {
    fn from(e: anyhow::Error) -> Self {
        SessionError::Fatal(e)
    }
}

/// One relayed conversation: handshake, then framed channels over Noise.
struct SessionCtx {
    identity: Arc<Identity>,
    handshake: Option<Handshake>,
    session: Option<Session>,
    reader: FrameReader,
    counted: bool,
}

impl SessionCtx {
    fn new(identity: Arc<Identity>) -> SessionCtx {
        SessionCtx {
            identity,
            handshake: None,
            session: None,
            reader: FrameReader::new(),
            counted: false,
        }
    }

    fn is_open(&self) -> bool {
        self.session.is_some()
    }

    /// Feed bytes that arrived over the relay; return bytes to send back.
    async fn on_relay_bytes(
        &mut self,
        state: &AppState,
        bytes: &[u8],
    ) -> std::result::Result<Vec<Vec<u8>>, SessionError> {
        // Still handshaking?
        if self.session.is_none() {
            let mut hs = match self.handshake.take() {
                Some(hs) => hs,
                None => Handshake::responder(self.identity.private_key())
                    .map_err(SessionError::Fatal)?,
            };
            hs.read_message(bytes).map_err(SessionError::Fatal)?;

            // The trust decision, made before we reply with anything useful.
            let caller = hs
                .remote_static()
                .ok_or_else(|| SessionError::Fatal(anyhow::anyhow!("IK revealed no static key")))?;
            let caller_b64 = crate::identity::b64_encode(&caller);
            let trusted = self
                .identity
                .is_trusted(&caller_b64)
                .map_err(SessionError::Fatal)?;
            if !trusted {
                return Err(SessionError::Untrusted { key: caller_b64 });
            }

            let reply = hs.write_message(&[]).map_err(SessionError::Fatal)?;
            let session = hs.into_session().map_err(SessionError::Fatal)?;
            let _ = self.identity.mark_seen(&caller_b64);
            tracing::info!("noise session established with a trusted device");
            self.session = Some(session);

            // Announce the milestone the client's connection indicator needs.
            let mut out = vec![reply];
            if let Some(frame) = self.encrypt_frame(
                Channel::Control,
                MessageType::Milestone,
                &Milestone {
                    stage: "handshake_done".into(),
                },
            ) {
                out.push(frame);
            }
            return Ok(out);
        }

        // Established: decrypt, reassemble frames, dispatch.
        let session = self.session.as_mut().expect("checked above");
        let plaintext = session.decrypt(bytes).map_err(SessionError::Fatal)?;
        self.reader.push(&plaintext);

        let mut replies = Vec::new();
        loop {
            let frame = match self.reader.next_frame() {
                Ok(Some(f)) => f,
                Ok(None) => break,
                Err(e) => return Err(SessionError::Fatal(e)),
            };
            for out in self.handle_frame(state, frame).await {
                replies.push(out);
            }
        }
        Ok(replies)
    }

    /// Serialise, frame and encrypt in one step. Returns `None` on an internal
    /// error rather than tearing down a working session.
    fn encrypt_frame<T: Serialize>(
        &mut self,
        channel: Channel,
        message_type: MessageType,
        value: &T,
    ) -> Option<Vec<u8>> {
        let session = self.session.as_mut()?;
        let frame = Frame::json(channel, message_type, value).ok()?;
        let bytes = frame.encode().ok()?;
        session.encrypt(&bytes).ok()
    }

    fn encrypt_error(&mut self, code: &str, message: &str) -> Option<Vec<u8>> {
        self.encrypt_frame(
            Channel::Control,
            MessageType::Error,
            &ProtocolError {
                code: code.to_string(),
                message: message.to_string(),
            },
        )
    }

    /// Serve one decoded frame.
    async fn handle_frame(&mut self, state: &AppState, frame: Frame) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        match (frame.channel, frame.message_type) {
            (Channel::Control, MessageType::Hello) => {
                let version = frame
                    .parse::<crate::channels::Hello>()
                    .map(|h| h.protocol_version)
                    .unwrap_or(0);
                if version != PROTOCOL_VERSION {
                    if let Some(b) = self.encrypt_error(
                        "E-0302",
                        &format!(
                            "this Agent speaks protocol {PROTOCOL_VERSION}, the client speaks {version}"
                        ),
                    ) {
                        out.push(b);
                    }
                    return out;
                }
                if let Some(b) = self.encrypt_frame(
                    Channel::Control,
                    MessageType::Milestone,
                    &Milestone {
                        stage: "channel_open".into(),
                    },
                ) {
                    out.push(b);
                }
            }
            (Channel::Telemetry, MessageType::Subscribe) => {
                let _ = frame.parse::<Subscribe>();
                // Send the latest immediately; the sampler pushes the rest.
                if let Some(snap) = state.store.latest() {
                    if let Some(b) =
                        self.encrypt_frame(Channel::Telemetry, MessageType::Snapshot, &snap)
                    {
                        out.push(b);
                    }
                }
            }
            (Channel::Telemetry, MessageType::History) => match frame.parse::<HistoryRequest>() {
                Ok(req) => {
                    let result = state.store.series(
                        &req.key,
                        req.from,
                        req.to,
                        req.max_points.unwrap_or(600),
                    );
                    match result {
                        Ok(series) => {
                            if let Some(b) = self.encrypt_frame(
                                Channel::Telemetry,
                                MessageType::HistoryResult,
                                &series,
                            ) {
                                out.push(b);
                            }
                        }
                        Err(e) => {
                            if let Some(b) = self.encrypt_error("E-0412", &format!("{e}")) {
                                out.push(b);
                            }
                        }
                    }
                }
                Err(e) => {
                    if let Some(b) = self.encrypt_error("E-0301", &format!("{e}")) {
                        out.push(b);
                    }
                }
            },
            (Channel::Actions, MessageType::Run) => {
                let cfg = state.cfg().await;
                match frame.parse::<RunAction>() {
                    Ok(req) => match cfg.action(&req.action_id).cloned() {
                        Some(action) => {
                            let outcome = crate::actions::run(&action).await;
                            if outcome.error.is_none() {
                                let _ = state.store.record_run(
                                    &req.action_id,
                                    crate::store::ActionRun {
                                        at: now_ms(),
                                        exit_code: outcome.exit_code,
                                        duration_s: outcome.duration_s,
                                    },
                                );
                            }
                            if let Some(b) = self.encrypt_frame(
                                Channel::Actions,
                                MessageType::Result,
                                &outcome,
                            ) {
                                out.push(b);
                            }
                        }
                        None => {
                            if let Some(b) = self.encrypt_error(
                                "E-0412",
                                &format!("no action `{}` in the allow-list", req.action_id),
                            ) {
                                out.push(b);
                            }
                        }
                    },
                    Err(e) => {
                        if let Some(b) = self.encrypt_error("E-0301", &format!("{e}")) {
                            out.push(b);
                        }
                    }
                }
            }
            (Channel::Files, _) => {
                // A defined, tested failure rather than a hang (§2.2).
                if let Some(b) =
                    self.encrypt_error("E-0420", "the files channel is not supported in v1")
                {
                    out.push(b);
                }
            }
            (channel, _) => {
                if let Some(b) = self.encrypt_error(
                    "E-0412",
                    &format!("the {} channel is not implemented yet", channel.name()),
                ) {
                    out.push(b);
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channels::Hello;
    use crate::noise::Handshake as ClientHandshake;

    /// Build a state whose identity trusts (or doesn't) a given client key.
    async fn state_with(trusted: Option<&str>) -> (AppState, tempdir::TempDir) {
        let dir = tempdir::TempDir::new("rdv-agent-test").unwrap();
        std::env::set_var("AGENT_STATE_DIR", dir.path());
        std::env::set_var("AGENT_CONFIG", dir.path().join("agent.toml"));
        std::env::set_var("AGENT_TOKEN", "T");
        let cfg = Arc::new(crate::config::Config::load());
        let state = crate::server::build_state(cfg).unwrap();
        if let Some(key) = trusted {
            state.identity.trust_device(key, "test phone").unwrap();
        }
        (state, dir)
    }

    /// Drive a client through the handshake against a `SessionCtx`, leaving the
    /// session ready to use.
    ///
    /// Note the `decrypt` of the milestone: every record must be consumed, in
    /// order, or the counter nonces drift apart and the next message fails to
    /// authenticate. That is the reliable-ordered-channel requirement (TC-6)
    /// showing up in a test — skipping it here broke three of them.
    async fn handshake(
        ctx: &mut SessionCtx,
        state: &AppState,
        client_priv: &[u8],
        agent_pub: &[u8],
    ) -> std::result::Result<(crate::noise::Session, Vec<Vec<u8>>), SessionError> {
        let mut client = ClientHandshake::initiator(client_priv, agent_pub).unwrap();
        let msg1 = client.write_message(&[]).unwrap();
        let replies = ctx.on_relay_bytes(state, &msg1).await?;
        client.read_message(&replies[0]).unwrap();
        let mut session = client.into_session().unwrap();
        // Consume the handshake_done milestone the Agent sends immediately after.
        for extra in replies.iter().skip(1) {
            session.decrypt(extra).unwrap();
        }
        Ok((session, replies))
    }

    #[tokio::test]
    async fn a_trusted_device_completes_the_handshake_and_gets_a_milestone() {
        let (client_priv, client_pub) = crate::noise::generate_keypair().unwrap();
        let client_b64 = crate::identity::b64_encode(&client_pub);
        let (state, _dir) = state_with(Some(&client_b64)).await;
        let agent_pub = state.identity.public_key().to_vec();

        let mut ctx = SessionCtx::new(state.identity.clone());
        // Handshake by hand here, so the milestone can be inspected rather than
        // consumed by the helper.
        let mut client = ClientHandshake::initiator(&client_priv, &agent_pub).unwrap();
        let msg1 = client.write_message(&[]).unwrap();
        let replies = ctx.on_relay_bytes(&state, &msg1).await.unwrap();
        client.read_message(&replies[0]).unwrap();
        let mut client_session = client.into_session().unwrap();
        assert!(ctx.is_open());

        // The second reply is the encrypted handshake_done milestone.
        assert_eq!(replies.len(), 2);
        let plain = client_session.decrypt(&replies[1]).unwrap();
        let (frame, _) = Frame::decode(&plain).unwrap().unwrap();
        assert_eq!(frame.channel, Channel::Control);
        assert_eq!(frame.message_type, MessageType::Milestone);
        assert_eq!(frame.parse::<Milestone>().unwrap().stage, "handshake_done");
    }

    #[tokio::test]
    async fn an_untrusted_device_is_refused_by_key_even_though_its_handshake_is_valid() {
        // Nobody is trusted.
        let (state, _dir) = state_with(None).await;
        let (client_priv, client_pub) = crate::noise::generate_keypair().unwrap();
        let agent_pub = state.identity.public_key().to_vec();

        let mut ctx = SessionCtx::new(state.identity.clone());
        let mut client = ClientHandshake::initiator(&client_priv, &agent_pub).unwrap();
        let msg1 = client.write_message(&[]).unwrap();

        match ctx.on_relay_bytes(&state, &msg1).await {
            Err(SessionError::Untrusted { key }) => {
                assert_eq!(key, crate::identity::b64_encode(&client_pub));
            }
            _ => panic!("an unpaired device must be refused"),
        }
        assert!(!ctx.is_open(), "and no session is left open");
    }

    #[tokio::test]
    async fn revoking_a_device_takes_effect_on_the_next_session() {
        let (client_priv, client_pub) = crate::noise::generate_keypair().unwrap();
        let client_b64 = crate::identity::b64_encode(&client_pub);
        let (state, _dir) = state_with(Some(&client_b64)).await;
        let agent_pub = state.identity.public_key().to_vec();

        let mut ctx = SessionCtx::new(state.identity.clone());
        assert!(handshake(&mut ctx, &state, &client_priv, &agent_pub)
            .await
            .is_ok());

        state.identity.revoke_device(&client_b64).unwrap();
        let mut ctx2 = SessionCtx::new(state.identity.clone());
        assert!(
            matches!(
                handshake(&mut ctx2, &state, &client_priv, &agent_pub).await,
                Err(SessionError::Untrusted { .. })
            ),
            "a revoked phone must not reconnect"
        );
    }

    #[tokio::test]
    async fn telemetry_and_history_are_served_over_the_encrypted_session() {
        let (client_priv, client_pub) = crate::noise::generate_keypair().unwrap();
        let (state, _dir) = state_with(Some(&crate::identity::b64_encode(&client_pub))).await;
        let agent_pub = state.identity.public_key().to_vec();

        // Give the store something real to answer with.
        let mut values = crate::metrics::Values::new();
        values.insert("cpu.temp_c".into(), 51.5);
        state.store.push(crate::store::Snapshot {
            produced_at: 1_700_000_000_000,
            stale_after: 15_000,
            very_stale_after: 60_000,
            values,
        });
        state.store.flush().unwrap();

        let mut ctx = SessionCtx::new(state.identity.clone());
        let (mut client_session, _) =
            handshake(&mut ctx, &state, &client_priv, &agent_pub).await.unwrap();

        // SUBSCRIBE → SNAPSHOT
        let req = Frame::json(
            Channel::Telemetry,
            MessageType::Subscribe,
            &Subscribe { interval_s: 5 },
        )
        .unwrap();
        let ct = client_session.encrypt(&req.encode().unwrap()).unwrap();
        let replies = ctx.on_relay_bytes(&state, &ct).await.unwrap();
        let plain = client_session.decrypt(&replies[0]).unwrap();
        let (frame, _) = Frame::decode(&plain).unwrap().unwrap();
        assert_eq!(frame.message_type, MessageType::Snapshot);
        let snap: serde_json::Value = frame.parse().unwrap();
        assert_eq!(snap["values"]["cpu.temp_c"], 51.5);

        // HISTORY → HISTORY_RESULT
        let req = Frame::json(
            Channel::Telemetry,
            MessageType::History,
            &HistoryRequest {
                key: "cpu.temp_c".into(),
                from: 1_699_999_000_000,
                to: 1_700_000_001_000,
                max_points: Some(100),
            },
        )
        .unwrap();
        let ct = client_session.encrypt(&req.encode().unwrap()).unwrap();
        let replies = ctx.on_relay_bytes(&state, &ct).await.unwrap();
        let plain = client_session.decrypt(&replies[0]).unwrap();
        let (frame, _) = Frame::decode(&plain).unwrap().unwrap();
        assert_eq!(frame.message_type, MessageType::HistoryResult);
        let series: serde_json::Value = frame.parse().unwrap();
        assert_eq!(series["samples"].as_array().unwrap().len(), 1);
        assert_eq!(series["rollup"], "raw");
    }

    #[tokio::test]
    async fn what_crosses_the_relay_is_ciphertext() {
        let (client_priv, client_pub) = crate::noise::generate_keypair().unwrap();
        let (state, _dir) = state_with(Some(&crate::identity::b64_encode(&client_pub))).await;
        let agent_pub = state.identity.public_key().to_vec();
        let mut values = crate::metrics::Values::new();
        values.insert("cpu.temp_c".into(), 51.5);
        state.store.push(crate::store::Snapshot {
            produced_at: 1_700_000_000_000,
            stale_after: 15_000,
            very_stale_after: 60_000,
            values,
        });

        let mut ctx = SessionCtx::new(state.identity.clone());
        let (mut client_session, _) =
            handshake(&mut ctx, &state, &client_priv, &agent_pub).await.unwrap();
        let req = Frame::json(
            Channel::Telemetry,
            MessageType::Subscribe,
            &Subscribe { interval_s: 5 },
        )
        .unwrap();
        let ct = client_session.encrypt(&req.encode().unwrap()).unwrap();
        let replies = ctx.on_relay_bytes(&state, &ct).await.unwrap();

        // This is exactly what the Rendezvous would see.
        let on_the_wire = &replies[0];
        for probe in [&b"cpu.temp_c"[..], b"51.5", b"snapshot", b"values"] {
            assert!(
                !on_the_wire.windows(probe.len()).any(|w| w == probe),
                "the relay would have seen {:?}",
                String::from_utf8_lossy(probe)
            );
        }
    }

    #[tokio::test]
    async fn a_protocol_version_mismatch_is_reported_with_a_code() {
        let (client_priv, client_pub) = crate::noise::generate_keypair().unwrap();
        let (state, _dir) = state_with(Some(&crate::identity::b64_encode(&client_pub))).await;
        let agent_pub = state.identity.public_key().to_vec();
        let mut ctx = SessionCtx::new(state.identity.clone());
        let (mut client_session, _) =
            handshake(&mut ctx, &state, &client_priv, &agent_pub).await.unwrap();

        let hello = Frame::json(
            Channel::Control,
            MessageType::Hello,
            &Hello {
                protocol_version: 99,
                client_info: "from the future".into(),
            },
        )
        .unwrap();
        let ct = client_session.encrypt(&hello.encode().unwrap()).unwrap();
        let replies = ctx.on_relay_bytes(&state, &ct).await.unwrap();
        let plain = client_session.decrypt(&replies[0]).unwrap();
        let (frame, _) = Frame::decode(&plain).unwrap().unwrap();
        let err: ProtocolError = frame.parse().unwrap();
        assert_eq!(err.code, "E-0302");
        assert!(err.message.contains("99"));
    }

    #[tokio::test]
    async fn the_files_channel_fails_in_a_defined_way() {
        let (client_priv, client_pub) = crate::noise::generate_keypair().unwrap();
        let (state, _dir) = state_with(Some(&crate::identity::b64_encode(&client_pub))).await;
        let agent_pub = state.identity.public_key().to_vec();
        let mut ctx = SessionCtx::new(state.identity.clone());
        let (mut client_session, _) =
            handshake(&mut ctx, &state, &client_priv, &agent_pub).await.unwrap();

        let frame = Frame::new(Channel::Files, MessageType::Data, vec![]);
        let ct = client_session.encrypt(&frame.encode().unwrap()).unwrap();
        let replies = ctx.on_relay_bytes(&state, &ct).await.unwrap();
        let plain = client_session.decrypt(&replies[0]).unwrap();
        let (frame, _) = Frame::decode(&plain).unwrap().unwrap();
        assert_eq!(frame.parse::<ProtocolError>().unwrap().code, "E-0420");
    }

    #[tokio::test]
    async fn an_unknown_action_id_is_refused_over_the_session_too() {
        let (client_priv, client_pub) = crate::noise::generate_keypair().unwrap();
        let (state, _dir) = state_with(Some(&crate::identity::b64_encode(&client_pub))).await;
        let agent_pub = state.identity.public_key().to_vec();
        let mut ctx = SessionCtx::new(state.identity.clone());
        let (mut client_session, _) =
            handshake(&mut ctx, &state, &client_priv, &agent_pub).await.unwrap();

        let run = Frame::json(
            Channel::Actions,
            MessageType::Run,
            &RunAction {
                action_id: "rm -rf /".into(),
            },
        )
        .unwrap();
        let ct = client_session.encrypt(&run.encode().unwrap()).unwrap();
        let replies = ctx.on_relay_bytes(&state, &ct).await.unwrap();
        let plain = client_session.decrypt(&replies[0]).unwrap();
        let (frame, _) = Frame::decode(&plain).unwrap().unwrap();
        let err: ProtocolError = frame.parse().unwrap();
        assert_eq!(err.code, "E-0412");
        assert!(err.message.contains("allow-list"));
    }

    #[tokio::test]
    async fn frames_split_across_noise_records_are_reassembled() {
        let (client_priv, client_pub) = crate::noise::generate_keypair().unwrap();
        let (state, _dir) = state_with(Some(&crate::identity::b64_encode(&client_pub))).await;
        let agent_pub = state.identity.public_key().to_vec();
        let mut ctx = SessionCtx::new(state.identity.clone());
        let (mut client_session, _) =
            handshake(&mut ctx, &state, &client_priv, &agent_pub).await.unwrap();

        let bytes = Frame::json(
            Channel::Control,
            MessageType::Hello,
            &Hello {
                protocol_version: PROTOCOL_VERSION,
                client_info: "split".into(),
            },
        )
        .unwrap()
        .encode()
        .unwrap();

        // Send the frame as two separate encrypted records.
        let (first, second) = bytes.split_at(5);
        let ct1 = client_session.encrypt(first).unwrap();
        assert!(
            ctx.on_relay_bytes(&state, &ct1).await.unwrap().is_empty(),
            "half a frame must produce no reply"
        );
        let ct2 = client_session.encrypt(second).unwrap();
        let replies = ctx.on_relay_bytes(&state, &ct2).await.unwrap();
        assert_eq!(replies.len(), 1, "the reassembled frame is answered once");
    }
}
