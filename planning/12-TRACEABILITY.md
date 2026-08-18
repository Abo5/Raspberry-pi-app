# 12 — Traceability: requirement → test

[SRS](02-SRS.md) §4 requires that every FR/NFR map to at least one test case
before its phase is "done". This is that map, for the scope built so far
(Phases 1–2).

It is written to be *falsifiable*: each row names a test you can run, or states
plainly that the requirement is not met yet and why. A row claiming coverage that
you cannot reproduce with the command given is a bug in this document.

```sh
cd agent      && cargo test        # 118 tests
cd client     && npx jest          # 95 tests
cd rendezvous && cargo test        # 37 tests
```

Legend: ✅ met and tested · 🟡 partly met · ⬜ not built yet (phase named)
· ❗ **specified but not met in the current build** — read these.

---

## Pairing & trust

| Req | Status | Evidence |
|---|---|---|
| FR-001 Agent generates a keypair + pairing QR | ✅ | A real X25519 static keypair, generated on first run, persisted `0600`, stable across restarts, and carried in the QR alongside the LAN details — `agent: identity::a_keypair_is_generated_once_and_then_reused`, `identity::the_private_key_is_written_unreadable_to_anyone_else`, `identity::a_world_readable_key_is_refused_rather_than_used`, `identity::a_corrupt_key_file_is_an_error_not_a_new_identity`, `identity::debugging_an_identity_never_prints_the_private_key`, `identity::a_pairing_offer_carries_the_key_and_expires`, `identity::two_offers_use_different_nonces`. Verified live on the Pi 5: same fingerprint across a restart, key file `-rw-------`. |
| FR-002 client scans, handshakes, derives a fingerprint | 🟡 | The **handshake exists and is tested** — `agent: noise::the_handshake_completes_and_both_ends_learn_the_others_key` and 14 sibling cases. The client does not yet run it: it reads the Agent's asserted identity over HTTP, which is why the app shows it as *unverified*. |
| FR-003 fingerprint as hex + 6 words, shown both sides | ✅ | Both sides derive it from the same key by the same algorithm, and the Agent prints it at startup for the user to compare — `agent: identity::the_six_words_match_the_clients_algorithm` (pinned against the client's own vector), `identity::the_fingerprint_is_a_function_of_the_key_and_nothing_else` (known SHA-256 vector), `identity::the_fingerprint_is_32_uppercase_hex_characters`; `client: fingerprint.test.ts`. |
| FR-004 trust record only after biometric | 🟡 | The Agent-side trust record is real (`identity::a_device_can_be_trusted_listed_and_revoked`), but the client cannot yet produce a key to be trusted, so there is nothing for the biometric to gate. |
| FR-005 mismatch aborts, logs a security event | 🟡 | The cryptographic half holds: an impostor cannot complete the handshake, and a client holding the wrong Agent key fails — `agent: noise::a_man_in_the_middle_cannot_complete_the_handshake`, `noise::a_client_that_has_the_wrong_agent_key_fails_rather_than_connecting`. The UI abort path waits on the client running the handshake. |
| FR-006 Agent rejects an un-trusted key | 🟡 | The trusted-device set is real and persistent, and the handshake reveals the caller's key **before the Agent replies**, which is the point at which an unknown device is dropped — `agent: identity::a_device_can_be_trusted_listed_and_revoked`, `identity::the_trust_list_survives_a_restart`, `noise::the_agent_can_reject_an_untrusted_client_before_replying`. On today's LAN transport the gate is still the bearer token — `api::a_request_without_the_token_is_rejected`, `api::a_request_with_the_wrong_token_is_rejected`. |
| FR-007 list/revoke trusted devices, rotate | 🟡 | Agent side done — `agent: identity::a_device_can_be_trusted_listed_and_revoked`, `identity::re_pairing_the_same_key_updates_it_rather_than_duplicating`, `identity::the_trust_file_is_not_world_readable_either`. The `DevicesKeys` screen is not wired to it. |
| FR-008 device passcode is a hard prerequisite | 🟡 | Enforced in the client's onboarding; no test. |

## Telemetry & history

| Req | Status | Evidence |
|---|---|---|
| FR-020 sample the metric set at a configurable interval | ✅ | `agent/src/metrics.rs` reads `/proc` + `/sys`; interval from `agent.toml` — `agent: config::a_partial_file_keeps_the_defaults_for_everything_else`. Verified live on a Pi 5 (11 series). |
| FR-021 stream snapshots with `producedAt` + staleness | ✅ | `agent: api::a_snapshot_before_the_first_sample_says_so_rather_than_inventing_one` (and the shape is asserted in `store::a_flushed_sample_comes_back_out`); the client sets `receivedAt` — `client: transport.test.ts` store assertions. |
| FR-022 persist with retention + downsampling; responses state their tier | ✅ | `agent: store::compaction_rolls_raw_into_the_one_minute_tier`, `store::higher_tiers_are_weighted_by_sample_count`, `store::retention_prunes_old_raw_but_keeps_the_rollup`, `store::compaction_is_idempotent`, `api::series_returns_real_samples_and_names_its_tier`. |
| FR-023 report coverage intervals so a transport gap ≠ an Agent gap | ✅ | `agent: store::coverage_splits_on_a_real_gap_and_not_on_a_normal_cadence`, `store::buffered_samples_count_as_coverage_so_stats_do_not_contradict_them`, `store::flushed_and_buffered_coverage_join_into_one_interval`, `store::a_real_gap_inside_the_buffer_is_still_reported_as_a_gap`, `api::series_states_when_a_window_was_only_partly_covered`. |
| FR-024 live tiles, sparklines, temperature chart with 80/85 °C | ✅ | Built; thresholds come from `SERIES` — `client: metrics.test.ts`, `format.test.ts`. |
| FR-025 cached values immediately, age-stamped | 🟡 | The store persists the last snapshot and the dashboard renders it age-stamped; no test asserts the "never blank for held data" property. |
| FR-026 draw gaps explicitly; never interpolate | 🟡 | **The line no longer crosses a gap** and the chart states its resolution — `client: history.test.ts`, `MetricChart` segments by time. Still missing: the *hatched region* the UX spec calls for; a gap currently reads as absence rather than as a marked band. |
| FR-027 time ranges scope everything together | ✅ | `RANGE_MS` drives every chart from one control; `client: metrics.test.ts`. |

## Shell

| Req | Status | Evidence |
|---|---|---|
| FR-040 PTY as a transient unit outside the Agent's sandbox | ✅ | `systemd-run --user --pty` with an honest fallback — `agent: shell::the_shell_really_runs_and_produces_output`, `shell::the_spawn_strategy_is_reported_honestly`. Verified live: `sandboxed=true`, unit `raspberry-shell-…`. |
| FR-041 window resize | ✅ | `agent/src/shell.rs` resize path + audit; `client: shell.test.ts` → "sends a resize as a control frame". |
| FR-042 audit every session, non-optional | ✅ | `agent: shell::audit_records_are_one_line_each_and_carry_a_timestamp`, `shell::a_detached_session_is_reaped_once_the_grace_period_passes` (asserts the `expired` record), `shell::shutdown_ends_every_session_and_records_why`. |
| FR-043 biometric re-auth before opening the shell | ✅ | `ShellScreen` refuses to open a PTY until `authenticateAsync` succeeds when the setting is on; the request is never sent first. Manual verification only — no test (needs a device). |
| FR-044 keyboard accessory bar | ✅ | Built (`⎋ ⇥ ^C … end session`). No test. |
| FR-045 session survives a drop, re-attachable within a grace period; scrollback never cleared by an error | ✅ | `agent: shell::output_produced_while_detached_is_buffered_for_replay`, `shell::an_attached_session_is_never_reaped`, `shell::a_session_whose_shell_exited_is_reaped_regardless_of_grace`; `client: shell.test.ts` → "detach leaves the PTY alive on the Pi; close asks the Pi to end it". Verified live end-to-end: same shell PID before and after a hard socket kill, with replayed output. |

## Actions

| Req | Status | Evidence |
|---|---|---|
| FR-060 only allow-listed operations; arbitrary commands are the shell's job | ✅ | `agent: api::running_an_unknown_action_is_a_404_and_never_a_shell`, `helper::the_helper_refuses_an_id_that_is_not_in_its_allow_list`, `helper::the_helper_will_not_accept_a_command_string`. |
| FR-061 each Action declares its metadata | ✅ | `agent: api::actions_come_from_the_allow_list_with_their_metadata`. |
| FR-062 report exit status + captured stderr | ✅ | `agent: actions::a_failing_command_reports_its_real_exit_code_and_stderr`, `helper::a_failing_privileged_action_reports_its_exit_code_and_stderr`; `client: transport.test.ts` → "reports a non-zero exit as a warning with the Pi stderr". Progress *streaming* is not implemented — the outcome is reported on completion. |
| FR-063 show the literal command; group destructive separately | ✅ | `ActionsScreen` renders `a.command` and groups by category with destructive styling. Metadata asserted in `agent: api::actions_come_from_the_allow_list_with_their_metadata`. |
| FR-064 four-gate destructive flow before sending | ✅ | `DestructiveConfirm` + `LocalAuthentication` in `ActionsScreen.confirmed`. No test (needs a device). |
| FR-065 tunnel-dropping actions advance on real events only | ✅ | `runAgentAction` → `watchForReturn` polls `/health`; each phase transition follows an observed result, never a timer. No test — a full reboot cycle is the only honest way to exercise it. |
| FR-066 no Action invocable from a widget/notification | ⬜ Phase 4 | No widgets or notifications exist yet, so nothing can violate it. |

## Alerts

| Req | Status | Evidence |
|---|---|---|
| FR-080 evaluate rules on every sample with dwell semantics | ✅ | `agent: rules::under_the_threshold_nothing_happens`, `rules::over_the_threshold_starts_the_dwell_clock_but_does_not_fire`, `rules::it_fires_only_after_the_dwell_has_elapsed`, `rules::a_new_extreme_updates_the_peak_of_an_open_alert`, `rules::a_below_rule_treats_a_lower_value_as_the_new_extreme`, `rules::clearing_the_predicate_resolves_the_open_alert`, `rules::a_dip_below_the_threshold_restarts_the_dwell` — mirroring the client's Jest cases, plus `rules::the_engine_fires_then_resolves_and_persists_both`, `rules::a_missing_value_is_skipped_rather_than_treated_as_zero`. |
| FR-081 alert history authoritative; client cannot delete | ✅ | There is no delete route — `agent: api::alerts_can_be_acked_and_snoozed_but_not_deleted`, `store::a_deleted_rule_keeps_its_alert_history`. |
| FR-082 backtest query | ✅ | `agent: rules::backtest_finds_a_span_that_held_long_enough`, `rules::backtest_ignores_a_spike_shorter_than_the_dwell`, `rules::backtest_counts_a_run_still_open_at_the_end_of_the_window`, `rules::backtest_does_not_count_an_open_run_that_is_still_too_short`, `rules::backtest_reads_the_stores_real_samples`, `api::backtest_reports_the_spans_and_the_history_it_had`. |
| FR-083 push wake with a contentless payload | 🟡 | The endpoint exists, is authenticated by a per-pair secret, and **has no field for content** — `rendezvous: zero_knowledge::a_wake_cannot_carry_content_and_needs_the_pair_secret`, `wire::push_registration_and_wake_are_authenticated`. Nothing is actually delivered: APNs credentials are Phase 4, and `NullPusher` records the wake and says so rather than reporting a delivery that didn't happen. |
| FR-084 rule editor with live backtest; alerts list; detail | ✅ | Wired to the Pi — `client: transport.test.ts` → "uses the Pi history and reports how much there was", "returns nothing rather than a simulated answer when the Pi is unreachable", "falls back to the simulation only for the demo Pi". |

## Connectivity

| Req | Status | Evidence |
|---|---|---|
| FR-100 Track A: connect directly over the LAN **(TLS)** | ❗ | Connection works and is tested; **TLS is not implemented** — the Agent serves plain HTTP. Documented as a deliberate exception in `agent/README.md` and surfaced in the app's Diagnostics screen ("no encryption"), but as written the requirement is not met. |
| FR-101 Track B: any network, no inbound port | 🟡 | The **broker** is built and tested — `rendezvous: broker::*` (13 cases: pairing, verbatim signalling, relay gating, per-peer quotas, pair isolation, reconnect), `wire::*` (10 cases over real sockets). The **two ends** are not: the Agent and client do not dial out, there is no ICE/WebRTC and no Noise session, so this requirement is not met end to end. |
| FR-102 observable handshake milestone events | ✅ | `connectLocal` drives milestones from real network events. Corrected in this pass: it used to log "handshake complete" and set `verified: true` on a transport that has neither; it now says "agent reached and token accepted" and reports `verified` only if the Pi was actually verified. |
| FR-103 "phone offline" ≠ "Pi offline" everywhere | 🟡 | Distinct copy/colour in `ConnectionBanner` and `States`; no test pins the invariant. |
| FR-104 backfill the missed telemetry gap on reconnect | 🟡 | The data exists (`/series` over the missed span, with coverage) and the client refetches history on reconnect; there is no dedicated backfill request or test. |

## Cross-cutting

| Req | Status | Evidence |
|---|---|---|
| FR-120 multiple Pis; switching tears down the previous tunnel | ✅ | `connectAgent`/`disconnectAgent`; `client: store.test.ts`. |
| FR-140 widgets | ⬜ Phase 4 | — |
| FR-160 remote desktop | ⬜ Phase 5 | The screen surface is simulated and the Agent reports `capabilities.screen = false` — `agent: api::the_agent_declares_what_it_can_actually_do`. |
| NFR-001 first live reading ≤ 2 s | 🟡 | Live snapshot is served immediately on WS attach; not measured. |
| NFR-002 keystroke round-trip ≤ 150 ms LAN | 🟡 | Not measured. |
| NFR-003 Agent idle CPU < 2%, RSS < 60 MB | 🟡 | Not measured. Sampling is a handful of small `/proc` reads and writes are batched, but that is an argument, not a measurement. |
| NFR-004 auto-reconnect; no Pi-side data loss across drops | ✅ | Pi-side durability tested: `agent: store::unflushed_samples_still_show_in_a_query`, and a clean stop flushes — verified live (85 buffered samples written on `SIGTERM`). |
| NFR-005 Agent survives client absence, network loss, its own restart | ✅ | State is on disk and reopened; verified live — history survived several restarts **with the real gaps between runs preserved** as separate coverage intervals. |
| NFR-006 no server-side plaintext | ✅ | **RDV-4** — `rendezvous: zero_knowledge::rdv4_a_full_dump_of_the_store_reveals_nothing` drives a realistic session (signalling carrying a hostname and key-shaped strings; a relayed conversation carrying telemetry, alert text and shell output; a push registration and a wake), then asserts on the structured dump **and the raw bytes of the database file**, and that exactly one table exists. Also `rendezvous: store::rdv4_a_full_dump_holds_no_readable_secrets`, `rendezvous: zero_knowledge::relayed_bytes_are_forwarded_unchanged_and_only_counted`, `rendezvous: wire::metrics_are_counters_and_never_name_a_pair`. The test was verified to fail when the property is deliberately broken. Caveat recorded in `rendezvous/README.md`: real push delivery (Phase 4) will need encrypted tokens rather than hashes, which changes what an operator can learn. |
| NFR-007 all transport encrypted | ❗ | Still not met on the LAN path — see FR-100. The **session crypto itself now exists and is tested** (`agent/src/noise.rs`: forward secrecy, tamper, replay and reorder rejection, cross-session isolation, rekey), but nothing carries it yet: the Agent and client do not speak it to each other. |
| NFR-008 biometric for destructive/security-sensitive actions | ✅ | Actions (FR-064) and the shell (FR-043). No automated test. |
| NFR-009 never display fabricated or interpolated data | ✅ | The most-tested property here: `agent: store::stats_report_the_uncovered_time_instead_of_averaging_over_it`, `store::an_unknown_series_is_empty_not_an_error`, `store::buffered_samples_count_as_coverage_so_stats_do_not_contradict_them`; `client: history.test.ts` (7 cases), `transport.test.ts` → "returns nothing rather than a simulated answer when the Pi is unreachable", `transport.test.ts` → "says which parts it could not load rather than showing stale data as current". The Diagnostics screen was corrected in this pass — it previously reported `Noise_IK` and byte counters for a plain-HTTP connection that has neither. |
| NFR-010 accessibility | ⬜ | Not audited. Colour is never the only status signal by construction, but Dynamic Type and VoiceOver have had no pass. |
| NFR-011 Pi 4 + Pi 5, Bookworm & Trixie | 🟡 | Verified on **Pi 5 / Trixie**. Pi 4 and Bookworm are untested; the metric sources are identical and SQLite is vendored, so the risk is low but unproven. CI cross-builds `aarch64`. |
| NFR-012 independently buildable & testable; unit tests for core logic | ✅ | Three independently buildable components. `.github/workflows/ci.yml`: client typecheck+jest, Agent and Rendezvous fmt+clippy+test, aarch64 cross-build, shellcheck. |
| NFR-013 structured logs; a diagnostics view surfacing connection facts | ✅ | `tracing` in the Agent, `/diagnostics` + `--diagnostics`, and the client's Diagnostics screen now reads them from the Pi. |
| NFR-014 licensing | 🟡 | MIT in place; the H.264 decision is still open (Phase 5). |
| NFR-015 bounded storage growth; minimised write amplification | ✅ | `agent: store::retention_prunes_old_raw_but_keeps_the_rollup`; batched writes asserted by `store::unflushed_samples_still_show_in_a_query` + `pending_len`. |

---

## Session crypto (Noise IK) — built, not yet carrying traffic

| Property | Status | Evidence |
|---|---|---|
| `Noise_IK_25519_ChaChaPoly_BLAKE2s` handshake completes; each end learns the other's static key | ✅ | `agent: noise::the_handshake_completes_and_both_ends_learn_the_others_key` |
| A man in the middle cannot complete it | ✅ | `agent: noise::a_man_in_the_middle_cannot_complete_the_handshake`, `noise::a_client_that_has_the_wrong_agent_key_fails_rather_than_connecting` |
| The Agent can reject an untrusted caller before replying | ✅ | `agent: noise::the_agent_can_reject_an_untrusted_client_before_replying` |
| Ciphertext hides the plaintext; repeats differ | ✅ | `agent: noise::ciphertext_does_not_contain_the_plaintext`, `noise::the_same_plaintext_encrypts_differently_each_time` |
| Tampering, replay and reordering are rejected | ✅ | `agent: noise::a_tampered_message_is_rejected`, `noise::a_replayed_message_is_rejected`, `noise::reordered_messages_are_rejected_which_is_why_the_channel_must_be_ordered` |
| Sessions are not interchangeable (forward secrecy in practice) | ✅ | `agent: noise::a_message_from_another_session_is_rejected`, `noise::two_sessions_between_the_same_keys_use_different_material` |
| Rekey works when coordinated, fails loudly when not | ✅ | `agent: noise::a_session_survives_a_rekey_when_both_ends_do_it`, `noise::a_one_sided_rekey_breaks_decryption_rather_than_silently_corrupting` |
| **Carrying real traffic** | ⬜ | Nothing uses it yet. The Agent still serves plain HTTP and the client still speaks HTTP to it. |

## Rendezvous (Track B broker)

| Req | Status | Evidence |
|---|---|---|
| RDV-1 signalling — match a pair, exchange candidates, never inspect | ✅ | `rendezvous: broker::signalling_is_forwarded_verbatim_and_never_parsed`, `broker::two_pairs_never_see_each_others_traffic`, `wire::signalling_crosses_the_wire_verbatim`. The bodies are typed as opaque JSON; nothing parses SDP. |
| RDV-2 relay — forward opaque frames, rate-limited, bandwidth-capped, no persistence | ✅ | `rendezvous: broker::relay_frames_arrive_at_the_other_end_byte_for_byte`, `broker::the_relay_only_opens_once_both_ends_have_asked`, `broker::an_oversized_frame_is_refused`, `broker::a_pair_that_relays_too_much_is_cut_off`, `broker::the_quota_is_per_peer_not_shared`, `wire::the_relay_carries_bytes_only_after_both_ends_ask`. |
| RDV-3 push wake — empty payload only | 🟡 | Authenticated and contentless by construction; delivers nothing until Phase 4. See FR-083. |
| RDV-4 a store dump reveals nothing (test-enforced) | ✅ | See NFR-006. |
| §2 never terminate/inspect the E2EE session | ✅ | Structural: the service holds no key and has no code path that decrypts. The relay moves `Vec<u8>` and counts the length. |
| §2 never log payloads or correlatable metadata | ✅ | Log lines carry a truncated pair id only; `/metrics` is counters — `wire::metrics_are_counters_and_never_name_a_pair`. |

## The short version of what is *not* true yet

1. **No transport encryption** (FR-100, NFR-007). The LAN link is a bearer token over
   plain HTTP. It is labelled as such in the app and the README, but it is a gap,
   not a design choice that survives to release.
2. **The pairing ceremony is half-built** (FR-002..007). The Agent has a real
   identity, a real fingerprint and a real trusted-device set, and the Noise
   handshake is implemented and tested — but the client does not run it, so what
   the app shows is an identity the Pi *asserts* over plain HTTP. The app now says
   so: a LAN-paired Pi is recorded as **not verified**.
2b. **Track B does not work end to end** (FR-101). The broker is built and tested,
   but neither the Agent nor the client dials out to it, and there is no ICE,
   WebRTC or Noise session yet. Nothing about remote access is usable today.
3. **Gaps are not hatched** (FR-026) — the line breaks, which is honest but less
   explicit than the UX spec asks for.
4. **Nothing about performance is measured** (NFR-001..003).
5. **No accessibility pass** (NFR-010).
6. **Pi 4 / Bookworm unverified** (NFR-011).
