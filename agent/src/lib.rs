//! Raspberry App Agent, as a library so both binaries share one definition of
//! the config and the allow-list:
//!
//! * `raspberry-agent` — the unprivileged daemon (telemetry, shell, rules, API).
//! * `raspberry-agent-helper` — the small root process that executes the
//!   privileged actions, validating ids against its own copy of the allow-list
//!   (planning/05-AGENT.md §1, §5).

pub mod actions;
pub mod channels;
pub mod config;
pub mod identity;
pub mod metrics;
pub mod noise;
pub mod rendezvous;
pub mod rules;
pub mod server;
pub mod shell;
pub mod store;
