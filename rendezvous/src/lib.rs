//! Raspberry App — Rendezvous (Track B).
//!
//! A deliberately dumb broker: it matches a phone with its Pi by an opaque
//! `rendezvous_id`, passes their signalling messages through untouched, relays
//! opaque frames when a direct path can't be established, and can send a
//! contentless wake push.
//!
//! What it cannot do is the point (planning/06-RENDEZVOUS.md §2): it never
//! terminates or inspects the end-to-end-encrypted session, never stores
//! telemetry, keys, fingerprints or alert text, and keeps exactly one durable
//! table. `tests/zero_knowledge.rs` drives real traffic through it and then
//! asserts on the whole database — RDV-4.

pub mod broker;
pub mod push;
pub mod server;
pub mod store;
