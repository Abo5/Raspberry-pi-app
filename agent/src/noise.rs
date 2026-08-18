//! The **Noise IK** session (planning/09-SECURITY.md §4, Track B).
//!
//! `Noise_IK_25519_ChaChaPoly_BLAKE2s`. IK is the right pattern here because the
//! client already learned the Agent's static public key at pairing: the initiator
//! knows the responder's key up front, and transmits its own encrypted, so a
//! passive observer never sees which device is connecting.
//!
//! What this gives us, and what it does not:
//!
//! * **Forward secrecy** — ephemeral keys per session, so a later key compromise
//!   does not decrypt recorded traffic.
//! * **Responder authentication** — an initiator that has the wrong static key for
//!   the Agent cannot complete the handshake. That is what makes a man in the
//!   middle at pairing detectable rather than silent.
//! * **Initiator authentication** — the Agent learns the client's static key from
//!   the handshake and refuses it unless it is in the trusted set.
//! * It does **not** protect against a user who confirms a fingerprint without
//!   reading it. Nothing in code can.
//!
//! The transport uses Noise's counter nonce, which requires a **reliable, ordered**
//! channel (TC-6): a reordered record fails to decrypt. That is a constraint on
//! the DataChannel configuration, recorded here because it is easy to lose.

use anyhow::{Context, Result};
use snow::{Builder, HandshakeState, TransportState};

/// The one parameter set. Written out rather than assembled, so a change is
/// visible in a diff.
pub const PARAMS: &str = "Noise_IK_25519_ChaChaPoly_BLAKE2s";

/// Noise's own limit on a single message.
pub const MAX_MESSAGE_LEN: usize = 65535;

/// Rekey after this many messages, so a very long session doesn't ride one key
/// forever. Rekeys are observable so Diagnostics can report them.
pub const REKEY_AFTER_MESSAGES: u64 = 100_000;

pub fn generate_keypair() -> Result<(Vec<u8>, Vec<u8>)> {
    let keypair = Builder::new(PARAMS.parse()?).generate_keypair()?;
    Ok((keypair.private, keypair.public))
}

/// Recover the public half of a stored private key.
///
/// `snow` has no accessor for the local static public key, so this uses the same
/// X25519 primitive `snow` itself resolves — base-point multiplication.
pub fn public_from_private(private: &[u8]) -> Result<Vec<u8>> {
    use snow::params::DHChoice;
    use snow::resolvers::{CryptoResolver, DefaultResolver};

    if private.len() != 32 {
        anyhow::bail!("an X25519 private key is 32 bytes, got {}", private.len());
    }
    let mut dh = DefaultResolver
        .resolve_dh(&DHChoice::Curve25519)
        .ok_or_else(|| anyhow::anyhow!("curve25519 is unavailable in this build"))?;
    dh.set(private);
    Ok(dh.pubkey().to_vec())
}

/// Which side of the handshake this is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Side {
    /// The client: knows the Agent's static key up front.
    Initiator,
    /// The Agent.
    Responder,
}

/// A handshake in progress.
pub struct Handshake {
    state: HandshakeState,
    side: Side,
}

impl Handshake {
    /// The client side. `remote_static` is the Agent key learned at pairing.
    pub fn initiator(local_private: &[u8], remote_static: &[u8]) -> Result<Handshake> {
        let state = Builder::new(PARAMS.parse()?)
            .local_private_key(local_private)
            .remote_public_key(remote_static)
            .build_initiator()
            .context("could not start the Noise handshake")?;
        Ok(Handshake {
            state,
            side: Side::Initiator,
        })
    }

    /// The Agent side.
    pub fn responder(local_private: &[u8]) -> Result<Handshake> {
        let state = Builder::new(PARAMS.parse()?)
            .local_private_key(local_private)
            .build_responder()
            .context("could not start the Noise handshake")?;
        Ok(Handshake {
            state,
            side: Side::Responder,
        })
    }

    pub fn side(&self) -> Side {
        self.side
    }

    /// Write the next handshake message.
    pub fn write_message(&mut self, payload: &[u8]) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; MAX_MESSAGE_LEN];
        let n = self.state.write_message(payload, &mut buf)?;
        buf.truncate(n);
        Ok(buf)
    }

    /// Read the next handshake message, returning its payload.
    pub fn read_message(&mut self, message: &[u8]) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; MAX_MESSAGE_LEN];
        let n = self
            .state
            .read_message(message, &mut buf)
            .context("the handshake message did not authenticate")?;
        buf.truncate(n);
        Ok(buf)
    }

    /// The peer's static public key, once the handshake has revealed it. For the
    /// responder this is what the trust check is made against.
    pub fn remote_static(&self) -> Option<Vec<u8>> {
        self.state.get_remote_static().map(|k| k.to_vec())
    }

    pub fn is_finished(&self) -> bool {
        self.state.is_handshake_finished()
    }

    /// Move into transport mode. Fails if the handshake is not complete.
    pub fn into_session(self) -> Result<Session> {
        if !self.state.is_handshake_finished() {
            anyhow::bail!("the handshake is not finished");
        }
        let remote_static = self.state.get_remote_static().map(|k| k.to_vec());
        Ok(Session {
            state: self.state.into_transport_mode()?,
            remote_static,
            sent: 0,
            received: 0,
            rekeys: 0,
        })
    }
}

/// An established session. Encrypts and decrypts; knows nothing about channels.
pub struct Session {
    state: TransportState,
    remote_static: Option<Vec<u8>>,
    sent: u64,
    received: u64,
    rekeys: u64,
}

impl Session {
    /// The peer's static public key.
    pub fn remote_static(&self) -> Option<&[u8]> {
        self.remote_static.as_deref()
    }

    pub fn messages_sent(&self) -> u64 {
        self.sent
    }
    pub fn messages_received(&self) -> u64 {
        self.received
    }
    /// How many times this session has rekeyed — surfaced in Diagnostics.
    pub fn rekeys(&self) -> u64 {
        self.rekeys
    }

    pub fn encrypt(&mut self, plaintext: &[u8]) -> Result<Vec<u8>> {
        // 16 bytes of ChaChaPoly tag on top of the plaintext.
        if plaintext.len() + 16 > MAX_MESSAGE_LEN {
            anyhow::bail!(
                "a Noise message holds at most {} plaintext bytes; split it before encrypting",
                MAX_MESSAGE_LEN - 16
            );
        }
        let mut buf = vec![0u8; plaintext.len() + 16];
        let n = self.state.write_message(plaintext, &mut buf)?;
        buf.truncate(n);
        self.sent += 1;
        self.maybe_rekey_outgoing();
        Ok(buf)
    }

    pub fn decrypt(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; ciphertext.len().max(16)];
        let n = self
            .state
            .read_message(ciphertext, &mut buf)
            .context("this message did not authenticate — it was tampered with, reordered, or is not for this session")?;
        buf.truncate(n);
        self.received += 1;
        Ok(buf)
    }

    /// Rekey both directions. Both ends must do this at the same message count,
    /// which is why the trigger is a fixed constant rather than a timer.
    pub fn rekey(&mut self) {
        self.state.rekey_outgoing();
        self.state.rekey_incoming();
        self.rekeys += 1;
    }

    fn maybe_rekey_outgoing(&mut self) {
        if self.sent.is_multiple_of(REKEY_AFTER_MESSAGES) {
            self.state.rekey_outgoing();
            self.rekeys += 1;
        }
    }
}

/// Run the two-message IK handshake between two in-process parties.
///
/// Used by the tests and by the local bring-up path; the real thing carries these
/// two messages over the DataChannel.
pub fn handshake_pair(
    initiator_private: &[u8],
    responder_private: &[u8],
    responder_public: &[u8],
) -> Result<(Session, Session, Vec<u8>)> {
    let mut initiator = Handshake::initiator(initiator_private, responder_public)?;
    let mut responder = Handshake::responder(responder_private)?;

    let msg1 = initiator.write_message(&[])?;
    responder.read_message(&msg1)?;
    // The responder now knows who is calling — before it replies.
    let client_static = responder
        .remote_static()
        .ok_or_else(|| anyhow::anyhow!("IK must reveal the initiator's static key"))?;

    let msg2 = responder.write_message(&[])?;
    initiator.read_message(&msg2)?;

    Ok((
        initiator.into_session()?,
        responder.into_session()?,
        client_static,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Parties {
        client_priv: Vec<u8>,
        client_pub: Vec<u8>,
        agent_priv: Vec<u8>,
        agent_pub: Vec<u8>,
    }

    fn parties() -> Parties {
        let (client_priv, client_pub) = generate_keypair().unwrap();
        let (agent_priv, agent_pub) = generate_keypair().unwrap();
        Parties {
            client_priv,
            client_pub,
            agent_priv,
            agent_pub,
        }
    }

    #[test]
    fn a_keypair_is_32_bytes_and_the_public_half_is_derivable() {
        let (private, public) = generate_keypair().unwrap();
        assert_eq!(private.len(), 32);
        assert_eq!(public.len(), 32);
        assert_eq!(
            public_from_private(&private).unwrap(),
            public,
            "reloading a stored private key must yield the same identity"
        );
    }

    #[test]
    fn the_handshake_completes_and_both_ends_learn_the_others_key() {
        let p = parties();
        let (mut client, mut agent, learned_client_key) =
            handshake_pair(&p.client_priv, &p.agent_priv, &p.agent_pub).unwrap();

        // The Agent learns exactly which device is calling.
        assert_eq!(learned_client_key, p.client_pub);
        assert_eq!(agent.remote_static().unwrap(), &p.client_pub[..]);
        // The client confirms it is talking to the Pi it paired with.
        assert_eq!(client.remote_static().unwrap(), &p.agent_pub[..]);

        // And the session works in both directions.
        let ct = client.encrypt(b"GET /snapshot").unwrap();
        assert_eq!(agent.decrypt(&ct).unwrap(), b"GET /snapshot");
        let ct = agent.encrypt(b"cpu.temp_c=51.2").unwrap();
        assert_eq!(client.decrypt(&ct).unwrap(), b"cpu.temp_c=51.2");
    }

    #[test]
    fn a_man_in_the_middle_cannot_complete_the_handshake() {
        // The attacker sits between and offers *its own* static key, which is what
        // a fingerprint mismatch at pairing would represent.
        let p = parties();
        let (attacker_priv, _attacker_pub) = generate_keypair().unwrap();

        // The client dials the real Agent's key, as it learned at pairing…
        let mut client = Handshake::initiator(&p.client_priv, &p.agent_pub).unwrap();
        // …but the attacker is the one answering.
        let mut attacker = Handshake::responder(&attacker_priv).unwrap();

        let msg1 = client.write_message(&[]).unwrap();
        // IK encrypts to the responder's static key: the attacker cannot read it.
        let result = attacker.read_message(&msg1);
        assert!(
            result.is_err(),
            "an impostor must not be able to process the first message"
        );
    }

    #[test]
    fn a_client_that_has_the_wrong_agent_key_fails_rather_than_connecting() {
        let p = parties();
        let (_other_priv, other_pub) = generate_keypair().unwrap();
        let mut client = Handshake::initiator(&p.client_priv, &other_pub).unwrap();
        let mut agent = Handshake::responder(&p.agent_priv).unwrap();
        let msg1 = client.write_message(&[]).unwrap();
        assert!(
            agent.read_message(&msg1).is_err(),
            "the Agent must reject a handshake aimed at a different identity"
        );
    }

    #[test]
    fn the_agent_can_reject_an_untrusted_client_before_replying() {
        let p = parties();
        let mut client = Handshake::initiator(&p.client_priv, &p.agent_pub).unwrap();
        let mut agent = Handshake::responder(&p.agent_priv).unwrap();

        let msg1 = client.write_message(&[]).unwrap();
        agent.read_message(&msg1).unwrap();

        // The decision point: the key is known before the Agent has said anything.
        let calling_key = agent.remote_static().unwrap();
        assert_eq!(calling_key, p.client_pub);
        let trusted: Vec<Vec<u8>> = vec![]; // nobody is trusted yet
        assert!(
            !trusted.contains(&calling_key),
            "an unknown device is identifiable at this point, and can simply be dropped"
        );
    }

    #[test]
    fn ciphertext_does_not_contain_the_plaintext() {
        let p = parties();
        let (mut client, _agent, _) =
            handshake_pair(&p.client_priv, &p.agent_priv, &p.agent_pub).unwrap();
        let secret = b"root password is hunter2";
        let ct = client.encrypt(secret).unwrap();
        assert!(!ct.windows(secret.len()).any(|w| w == secret));
        assert_eq!(ct.len(), secret.len() + 16, "plaintext length + tag");
    }

    #[test]
    fn the_same_plaintext_encrypts_differently_each_time() {
        let p = parties();
        let (mut client, _agent, _) =
            handshake_pair(&p.client_priv, &p.agent_priv, &p.agent_pub).unwrap();
        let a = client.encrypt(b"same").unwrap();
        let b = client.encrypt(b"same").unwrap();
        assert_ne!(a, b, "the counter nonce must make these differ");
    }

    #[test]
    fn a_tampered_message_is_rejected() {
        let p = parties();
        let (mut client, mut agent, _) =
            handshake_pair(&p.client_priv, &p.agent_priv, &p.agent_pub).unwrap();
        let mut ct = client.encrypt(b"restart the service").unwrap();
        ct[3] ^= 0x01; // flip one bit
        let err = agent.decrypt(&ct).unwrap_err().to_string();
        assert!(err.contains("did not authenticate"), "got: {err}");
    }

    #[test]
    fn a_replayed_message_is_rejected() {
        let p = parties();
        let (mut client, mut agent, _) =
            handshake_pair(&p.client_priv, &p.agent_priv, &p.agent_pub).unwrap();
        let ct = client.encrypt(b"reboot").unwrap();
        assert_eq!(agent.decrypt(&ct).unwrap(), b"reboot");
        // The counter has moved on; the same bytes will not decrypt again.
        assert!(
            agent.decrypt(&ct).is_err(),
            "replaying `reboot` must not work twice"
        );
    }

    #[test]
    fn reordered_messages_are_rejected_which_is_why_the_channel_must_be_ordered() {
        let p = parties();
        let (mut client, mut agent, _) =
            handshake_pair(&p.client_priv, &p.agent_priv, &p.agent_pub).unwrap();
        let first = client.encrypt(b"one").unwrap();
        let second = client.encrypt(b"two").unwrap();
        // Delivering out of order fails — TC-6, the reason the DataChannel must be
        // reliable and ordered.
        assert!(agent.decrypt(&second).is_err());
        let _ = first;
    }

    #[test]
    fn a_message_from_another_session_is_rejected() {
        let p = parties();
        let (mut client_a, _agent_a, _) =
            handshake_pair(&p.client_priv, &p.agent_priv, &p.agent_pub).unwrap();
        let (_client_b, mut agent_b, _) =
            handshake_pair(&p.client_priv, &p.agent_priv, &p.agent_pub).unwrap();
        let ct = client_a.encrypt(b"hello").unwrap();
        assert!(
            agent_b.decrypt(&ct).is_err(),
            "sessions must not be interchangeable, even between the same two keys"
        );
    }

    #[test]
    fn two_sessions_between_the_same_keys_use_different_material() {
        let p = parties();
        let (mut a, _, _) = handshake_pair(&p.client_priv, &p.agent_priv, &p.agent_pub).unwrap();
        let (mut b, _, _) = handshake_pair(&p.client_priv, &p.agent_priv, &p.agent_pub).unwrap();
        // Forward secrecy in practice: identical plaintext, different ciphertext.
        assert_ne!(
            a.encrypt(b"identical").unwrap(),
            b.encrypt(b"identical").unwrap()
        );
    }

    #[test]
    fn a_session_survives_a_rekey_when_both_ends_do_it() {
        let p = parties();
        let (mut client, mut agent, _) =
            handshake_pair(&p.client_priv, &p.agent_priv, &p.agent_pub).unwrap();
        let ct = client.encrypt(b"before").unwrap();
        assert_eq!(agent.decrypt(&ct).unwrap(), b"before");

        client.rekey();
        agent.rekey();
        assert_eq!(client.rekeys(), 1);

        let ct = client.encrypt(b"after").unwrap();
        assert_eq!(
            agent.decrypt(&ct).unwrap(),
            b"after",
            "a coordinated rekey must not break the session"
        );
    }

    #[test]
    fn a_one_sided_rekey_breaks_decryption_rather_than_silently_corrupting() {
        let p = parties();
        let (mut client, mut agent, _) =
            handshake_pair(&p.client_priv, &p.agent_priv, &p.agent_pub).unwrap();
        client.rekey(); // the Agent does not
        let ct = client.encrypt(b"payload").unwrap();
        assert!(agent.decrypt(&ct).is_err());
    }

    #[test]
    fn an_oversized_payload_is_refused_with_advice_rather_than_truncated() {
        let p = parties();
        let (mut client, _agent, _) =
            handshake_pair(&p.client_priv, &p.agent_priv, &p.agent_pub).unwrap();
        let err = client
            .encrypt(&vec![0u8; MAX_MESSAGE_LEN])
            .unwrap_err()
            .to_string();
        assert!(err.contains("split it"), "got: {err}");
        // The largest legal payload still works.
        assert!(client.encrypt(&vec![0u8; MAX_MESSAGE_LEN - 16]).is_ok());
    }

    #[test]
    fn a_session_cannot_be_taken_from_an_unfinished_handshake() {
        let p = parties();
        let client = Handshake::initiator(&p.client_priv, &p.agent_pub).unwrap();
        assert!(!client.is_finished());
        assert!(client.into_session().is_err());
    }

    #[test]
    fn message_counters_are_tracked_for_diagnostics() {
        let p = parties();
        let (mut client, mut agent, _) =
            handshake_pair(&p.client_priv, &p.agent_priv, &p.agent_pub).unwrap();
        for _ in 0..5 {
            let ct = client.encrypt(b"x").unwrap();
            agent.decrypt(&ct).unwrap();
        }
        assert_eq!(client.messages_sent(), 5);
        assert_eq!(agent.messages_received(), 5);
        assert_eq!(client.rekeys(), 0);
    }
}
