//! Signalling + relay (planning/06-RENDEZVOUS.md §1, RDV-1/RDV-2).
//!
//! The broker holds, in memory only, the two live WebSocket ends of each
//! `rendezvous_id` and moves messages between them. It is deliberately dumb:
//!
//! * **It routes; it does not read.** `offer`/`answer`/`ice` bodies are carried
//!   as opaque JSON values, and relay frames as opaque bytes. Nothing here parses
//!   SDP semantics or looks inside a frame.
//! * **It never terminates the E2EE session.** The Noise session runs between the
//!   phone and the Pi; this service has no key and no way to obtain one.
//! * **Nothing lands on disk.** The only durable state is the push table in
//!   `store.rs`; a live session leaves nothing behind.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

/// Which end of a pair a connection is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Agent,
    Client,
}

impl Role {
    pub fn peer(self) -> Role {
        match self {
            Role::Agent => Role::Client,
            Role::Client => Role::Agent,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Agent => "agent",
            Role::Client => "client",
        }
    }
}

/// What a connected peer can send us.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Inbound {
    Register {
        role: Role,
        rendezvous_id: String,
    },
    /// Session-description and candidate exchange. The body is carried verbatim.
    Offer {
        #[serde(default)]
        sdp: serde_json::Value,
    },
    Answer {
        #[serde(default)]
        sdp: serde_json::Value,
    },
    Ice {
        #[serde(default)]
        candidate: serde_json::Value,
    },
    /// Give up on a direct path and ask for the relay.
    RelayRequest,
    Bye,
}

/// What we send back.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Outbound {
    Registered {
        ok: bool,
        /// Whether the other end of this pair is already here.
        peer_present: bool,
    },
    /// The peer arrived or left, so the other end can stop waiting.
    PeerState {
        present: bool,
    },
    Offer {
        sdp: serde_json::Value,
    },
    Answer {
        sdp: serde_json::Value,
    },
    Ice {
        candidate: serde_json::Value,
    },
    /// Both ends are now in relay mode; binary frames will be forwarded.
    RelayReady,
    Error {
        code: &'static str,
        message: String,
    },
}

/// Anything we hand to a connection task: JSON control, or opaque relay bytes.
#[derive(Debug, Clone, PartialEq)]
pub enum Egress {
    Control(Outbound),
    /// Relay payload. Never inspected.
    Frame(Vec<u8>),
    Close,
}

struct Peer {
    tx: mpsc::UnboundedSender<Egress>,
    relay_requested: bool,
    /// Bytes this peer has pushed through the relay, for the per-pair cap.
    relayed_bytes: u64,
}

#[derive(Default)]
struct Pair {
    peers: HashMap<Role, Peer>,
}

/// Limits that keep one pair from costing the operator real money.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Largest single relay frame.
    pub max_frame_bytes: usize,
    /// Total relayed bytes per peer per session.
    pub max_session_bytes: u64,
    /// Registrations accepted per rendezvous_id before we start refusing.
    pub max_registrations_per_id: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_frame_bytes: 256 * 1024,
            max_session_bytes: 512 * 1024 * 1024,
            max_registrations_per_id: 600,
        }
    }
}

/// Why a send didn't happen. Returned rather than logged-and-swallowed so the
/// caller can tell the peer the truth.
#[derive(Debug, PartialEq)]
pub enum RouteError {
    NotRegistered,
    NoPeer,
    NotInRelayMode,
    FrameTooLarge { limit: usize },
    SessionQuotaExceeded { limit: u64 },
}

impl RouteError {
    pub fn code(&self) -> &'static str {
        match self {
            RouteError::NotRegistered => "E-0501",
            RouteError::NoPeer => "E-0502",
            RouteError::NotInRelayMode => "E-0503",
            RouteError::FrameTooLarge { .. } => "E-0504",
            RouteError::SessionQuotaExceeded { .. } => "E-0505",
        }
    }
    pub fn message(&self) -> String {
        match self {
            RouteError::NotRegistered => "register before sending anything else".into(),
            RouteError::NoPeer => "the other end of this pair is not connected".into(),
            RouteError::NotInRelayMode => {
                "both ends must request the relay before frames are forwarded".into()
            }
            RouteError::FrameTooLarge { limit } => {
                format!("frame larger than the {limit}-byte limit")
            }
            RouteError::SessionQuotaExceeded { limit } => {
                format!("this session has relayed its {limit}-byte allowance")
            }
        }
    }
}

/// The live routing table. Cloneable handle; one per service.
#[derive(Clone)]
pub struct Broker {
    pairs: Arc<Mutex<HashMap<String, Pair>>>,
    limits: Limits,
    registrations: Arc<Mutex<HashMap<String, u64>>>,
    relayed_total: Arc<AtomicU64>,
}

impl Broker {
    pub fn new(limits: Limits) -> Broker {
        Broker {
            pairs: Arc::new(Mutex::new(HashMap::new())),
            limits,
            registrations: Arc::new(Mutex::new(HashMap::new())),
            relayed_total: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// Total bytes relayed since start — a counter, never content.
    pub fn relayed_bytes(&self) -> u64 {
        self.relayed_total.load(Ordering::Relaxed)
    }

    pub fn live_pairs(&self) -> usize {
        self.pairs.lock().unwrap().len()
    }

    pub fn live_connections(&self) -> usize {
        self.pairs
            .lock()
            .unwrap()
            .values()
            .map(|p| p.peers.len())
            .sum()
    }

    /// Attach a connection to a pair. Replaces an existing connection in the same
    /// role — a reconnecting phone must not be locked out by its own stale socket.
    pub fn register(
        &self,
        rendezvous_id: &str,
        role: Role,
        tx: mpsc::UnboundedSender<Egress>,
    ) -> Result<bool, RouteError> {
        {
            let mut counts = self.registrations.lock().unwrap();
            let n = counts.entry(rendezvous_id.to_string()).or_insert(0);
            *n += 1;
            if *n > self.limits.max_registrations_per_id {
                return Err(RouteError::SessionQuotaExceeded {
                    limit: self.limits.max_registrations_per_id,
                });
            }
        }

        let mut pairs = self.pairs.lock().unwrap();
        let pair = pairs.entry(rendezvous_id.to_string()).or_default();
        if let Some(old) = pair.peers.remove(&role) {
            let _ = old.tx.send(Egress::Close);
        }
        pair.peers.insert(
            role,
            Peer {
                tx,
                relay_requested: false,
                relayed_bytes: 0,
            },
        );
        let peer_present = pair.peers.contains_key(&role.peer());
        if peer_present {
            if let Some(other) = pair.peers.get(&role.peer()) {
                let _ = other
                    .tx
                    .send(Egress::Control(Outbound::PeerState { present: true }));
            }
        }
        Ok(peer_present)
    }

    /// Detach a connection and tell the other end it is now alone.
    pub fn unregister(&self, rendezvous_id: &str, role: Role) {
        let mut pairs = self.pairs.lock().unwrap();
        let Some(pair) = pairs.get_mut(rendezvous_id) else {
            return;
        };
        pair.peers.remove(&role);
        if let Some(other) = pair.peers.get(&role.peer()) {
            let _ = other
                .tx
                .send(Egress::Control(Outbound::PeerState { present: false }));
        }
        if pair.peers.is_empty() {
            pairs.remove(rendezvous_id);
        }
    }

    /// Forward a control message to the other end, verbatim.
    pub fn route_control(
        &self,
        rendezvous_id: &str,
        from: Role,
        msg: Outbound,
    ) -> Result<(), RouteError> {
        let pairs = self.pairs.lock().unwrap();
        let pair = pairs.get(rendezvous_id).ok_or(RouteError::NotRegistered)?;
        let peer = pair.peers.get(&from.peer()).ok_or(RouteError::NoPeer)?;
        peer.tx
            .send(Egress::Control(msg))
            .map_err(|_| RouteError::NoPeer)
    }

    /// Mark this end as wanting the relay. When both ends have asked, both are
    /// told it is ready.
    pub fn request_relay(&self, rendezvous_id: &str, from: Role) -> Result<bool, RouteError> {
        let mut pairs = self.pairs.lock().unwrap();
        let pair = pairs
            .get_mut(rendezvous_id)
            .ok_or(RouteError::NotRegistered)?;
        {
            let me = pair.peers.get_mut(&from).ok_or(RouteError::NotRegistered)?;
            me.relay_requested = true;
        }
        let both = pair
            .peers
            .get(&from.peer())
            .map(|p| p.relay_requested)
            .unwrap_or(false);
        if both {
            for peer in pair.peers.values() {
                let _ = peer.tx.send(Egress::Control(Outbound::RelayReady));
            }
        }
        Ok(both)
    }

    /// Forward one opaque relay frame. The bytes are not inspected, logged, or
    /// stored — only counted.
    pub fn relay(
        &self,
        rendezvous_id: &str,
        from: Role,
        frame: Vec<u8>,
    ) -> Result<usize, RouteError> {
        if frame.len() > self.limits.max_frame_bytes {
            return Err(RouteError::FrameTooLarge {
                limit: self.limits.max_frame_bytes,
            });
        }
        let mut pairs = self.pairs.lock().unwrap();
        let pair = pairs
            .get_mut(rendezvous_id)
            .ok_or(RouteError::NotRegistered)?;

        let sender_ready = pair
            .peers
            .get(&from)
            .ok_or(RouteError::NotRegistered)?
            .relay_requested;
        let peer_ready = pair
            .peers
            .get(&from.peer())
            .ok_or(RouteError::NoPeer)?
            .relay_requested;
        if !sender_ready || !peer_ready {
            return Err(RouteError::NotInRelayMode);
        }

        {
            let me = pair.peers.get_mut(&from).ok_or(RouteError::NotRegistered)?;
            let next = me.relayed_bytes + frame.len() as u64;
            if next > self.limits.max_session_bytes {
                return Err(RouteError::SessionQuotaExceeded {
                    limit: self.limits.max_session_bytes,
                });
            }
            me.relayed_bytes = next;
        }

        let n = frame.len();
        let peer = pair.peers.get(&from.peer()).ok_or(RouteError::NoPeer)?;
        peer.tx
            .send(Egress::Frame(frame))
            .map_err(|_| RouteError::NoPeer)?;
        self.relayed_total.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn broker() -> Broker {
        Broker::new(Limits::default())
    }

    fn peer() -> (
        mpsc::UnboundedSender<Egress>,
        mpsc::UnboundedReceiver<Egress>,
    ) {
        mpsc::unbounded_channel()
    }

    fn drain(rx: &mut mpsc::UnboundedReceiver<Egress>) -> Vec<Egress> {
        let mut out = Vec::new();
        while let Ok(m) = rx.try_recv() {
            out.push(m);
        }
        out
    }

    #[test]
    fn the_first_end_to_arrive_is_told_it_is_alone() {
        let b = broker();
        let (tx, _rx) = peer();
        assert!(!b.register("rdv", Role::Agent, tx).unwrap());
        assert_eq!(b.live_pairs(), 1);
    }

    #[test]
    fn the_second_end_is_told_the_peer_is_there_and_so_is_the_first() {
        let b = broker();
        let (tx_a, mut rx_a) = peer();
        let (tx_c, _rx_c) = peer();
        b.register("rdv", Role::Agent, tx_a).unwrap();
        assert!(b.register("rdv", Role::Client, tx_c).unwrap());
        assert_eq!(
            drain(&mut rx_a),
            vec![Egress::Control(Outbound::PeerState { present: true })]
        );
    }

    #[test]
    fn signalling_is_forwarded_verbatim_and_never_parsed() {
        let b = broker();
        let (tx_a, _rx_a) = peer();
        let (tx_c, mut rx_c) = peer();
        b.register("rdv", Role::Agent, tx_a).unwrap();
        b.register("rdv", Role::Client, tx_c).unwrap();
        drain(&mut rx_c);

        // Deliberately not valid SDP: the broker has no business knowing.
        let sdp = serde_json::json!({ "anything": ["at", "all"], "n": 42 });
        b.route_control("rdv", Role::Agent, Outbound::Offer { sdp: sdp.clone() })
            .unwrap();
        assert_eq!(
            drain(&mut rx_c),
            vec![Egress::Control(Outbound::Offer { sdp })]
        );
    }

    #[test]
    fn a_message_with_no_peer_is_refused_rather_than_dropped_silently() {
        let b = broker();
        let (tx, _rx) = peer();
        b.register("rdv", Role::Agent, tx).unwrap();
        let err = b
            .route_control("rdv", Role::Agent, Outbound::RelayReady)
            .unwrap_err();
        assert_eq!(err, RouteError::NoPeer);
        assert_eq!(err.code(), "E-0502");
    }

    #[test]
    fn an_unknown_pair_is_refused() {
        let b = broker();
        assert_eq!(
            b.route_control("nope", Role::Agent, Outbound::RelayReady)
                .unwrap_err(),
            RouteError::NotRegistered
        );
    }

    #[test]
    fn the_relay_only_opens_once_both_ends_have_asked() {
        let b = broker();
        let (tx_a, mut rx_a) = peer();
        let (tx_c, mut rx_c) = peer();
        b.register("rdv", Role::Agent, tx_a).unwrap();
        b.register("rdv", Role::Client, tx_c).unwrap();
        drain(&mut rx_a);
        drain(&mut rx_c);

        assert!(!b.request_relay("rdv", Role::Agent).unwrap());
        assert!(drain(&mut rx_c).is_empty(), "nothing is announced yet");
        // Sending before both ends agreed must fail.
        assert_eq!(
            b.relay("rdv", Role::Agent, vec![1, 2, 3]).unwrap_err(),
            RouteError::NotInRelayMode
        );

        assert!(b.request_relay("rdv", Role::Client).unwrap());
        assert_eq!(
            drain(&mut rx_a),
            vec![Egress::Control(Outbound::RelayReady)]
        );
        assert_eq!(
            drain(&mut rx_c),
            vec![Egress::Control(Outbound::RelayReady)]
        );
    }

    #[test]
    fn relay_frames_arrive_at_the_other_end_byte_for_byte() {
        let b = broker();
        let (tx_a, mut rx_a) = peer();
        let (tx_c, mut rx_c) = peer();
        b.register("rdv", Role::Agent, tx_a).unwrap();
        b.register("rdv", Role::Client, tx_c).unwrap();
        b.request_relay("rdv", Role::Agent).unwrap();
        b.request_relay("rdv", Role::Client).unwrap();
        drain(&mut rx_a);
        drain(&mut rx_c);

        // Ciphertext-shaped bytes, including a NUL and high bytes.
        let frame: Vec<u8> = vec![0x00, 0xff, 0x10, b'N', b'o', b'i', b's', b'e', 0x7f];
        assert_eq!(b.relay("rdv", Role::Agent, frame.clone()).unwrap(), 9);
        assert_eq!(drain(&mut rx_c), vec![Egress::Frame(frame.clone())]);

        // …and back the other way.
        b.relay("rdv", Role::Client, frame.clone()).unwrap();
        assert_eq!(drain(&mut rx_a), vec![Egress::Frame(frame)]);
        assert_eq!(b.relayed_bytes(), 18);
    }

    #[test]
    fn an_oversized_frame_is_refused() {
        let b = Broker::new(Limits {
            max_frame_bytes: 16,
            ..Limits::default()
        });
        let (tx_a, _a) = peer();
        let (tx_c, _c) = peer();
        b.register("rdv", Role::Agent, tx_a).unwrap();
        b.register("rdv", Role::Client, tx_c).unwrap();
        b.request_relay("rdv", Role::Agent).unwrap();
        b.request_relay("rdv", Role::Client).unwrap();
        assert_eq!(
            b.relay("rdv", Role::Agent, vec![0; 17]).unwrap_err(),
            RouteError::FrameTooLarge { limit: 16 }
        );
    }

    #[test]
    fn a_pair_that_relays_too_much_is_cut_off() {
        let b = Broker::new(Limits {
            max_session_bytes: 10,
            ..Limits::default()
        });
        let (tx_a, _a) = peer();
        let (tx_c, _c) = peer();
        b.register("rdv", Role::Agent, tx_a).unwrap();
        b.register("rdv", Role::Client, tx_c).unwrap();
        b.request_relay("rdv", Role::Agent).unwrap();
        b.request_relay("rdv", Role::Client).unwrap();
        b.relay("rdv", Role::Agent, vec![0; 8]).unwrap();
        assert_eq!(
            b.relay("rdv", Role::Agent, vec![0; 8]).unwrap_err(),
            RouteError::SessionQuotaExceeded { limit: 10 }
        );
    }

    #[test]
    fn the_quota_is_per_peer_not_shared() {
        let b = Broker::new(Limits {
            max_session_bytes: 10,
            ..Limits::default()
        });
        let (tx_a, _a) = peer();
        let (tx_c, _c) = peer();
        b.register("rdv", Role::Agent, tx_a).unwrap();
        b.register("rdv", Role::Client, tx_c).unwrap();
        b.request_relay("rdv", Role::Agent).unwrap();
        b.request_relay("rdv", Role::Client).unwrap();
        b.relay("rdv", Role::Agent, vec![0; 9]).unwrap();
        // The client hasn't used its own allowance.
        assert!(b.relay("rdv", Role::Client, vec![0; 9]).is_ok());
    }

    #[test]
    fn a_reconnecting_end_replaces_its_own_stale_socket() {
        let b = broker();
        let (tx_old, mut rx_old) = peer();
        let (tx_new, _rx_new) = peer();
        b.register("rdv", Role::Client, tx_old).unwrap();
        b.register("rdv", Role::Client, tx_new).unwrap();
        assert_eq!(drain(&mut rx_old), vec![Egress::Close]);
        assert_eq!(b.live_connections(), 1, "not two clients on one pair");
    }

    #[test]
    fn a_departing_end_leaves_the_other_informed_and_the_pair_tidy() {
        let b = broker();
        let (tx_a, _rx_a) = peer();
        let (tx_c, mut rx_c) = peer();
        b.register("rdv", Role::Agent, tx_a).unwrap();
        b.register("rdv", Role::Client, tx_c).unwrap();
        drain(&mut rx_c);

        b.unregister("rdv", Role::Agent);
        assert_eq!(
            drain(&mut rx_c),
            vec![Egress::Control(Outbound::PeerState { present: false })]
        );
        assert_eq!(b.live_pairs(), 1, "the client is still here");

        b.unregister("rdv", Role::Client);
        assert_eq!(b.live_pairs(), 0, "an empty pair is forgotten entirely");
    }

    #[test]
    fn two_pairs_never_see_each_others_traffic() {
        let b = broker();
        let (tx_a1, _r) = peer();
        let (tx_c1, mut rx_c1) = peer();
        let (tx_a2, _r2) = peer();
        let (tx_c2, mut rx_c2) = peer();
        b.register("pair-1", Role::Agent, tx_a1).unwrap();
        b.register("pair-1", Role::Client, tx_c1).unwrap();
        b.register("pair-2", Role::Agent, tx_a2).unwrap();
        b.register("pair-2", Role::Client, tx_c2).unwrap();
        for id in ["pair-1", "pair-2"] {
            b.request_relay(id, Role::Agent).unwrap();
            b.request_relay(id, Role::Client).unwrap();
        }
        drain(&mut rx_c1);
        drain(&mut rx_c2);

        b.relay("pair-1", Role::Agent, vec![1, 1, 1]).unwrap();
        assert_eq!(drain(&mut rx_c1), vec![Egress::Frame(vec![1, 1, 1])]);
        assert!(
            drain(&mut rx_c2).is_empty(),
            "pair-2 must see nothing of pair-1"
        );
    }

    #[test]
    fn registering_the_same_id_endlessly_is_refused() {
        let b = Broker::new(Limits {
            max_registrations_per_id: 3,
            ..Limits::default()
        });
        for _ in 0..3 {
            let (tx, _rx) = peer();
            b.register("rdv", Role::Client, tx).unwrap();
        }
        let (tx, _rx) = peer();
        assert!(matches!(
            b.register("rdv", Role::Client, tx).unwrap_err(),
            RouteError::SessionQuotaExceeded { .. }
        ));
    }
}
