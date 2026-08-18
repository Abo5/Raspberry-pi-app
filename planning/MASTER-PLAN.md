# Master Plan — Raspberry App, from zero to shipped

The single, complete, sequential plan for the whole project: everything already
built, and every remaining step to a finished, released product. Clear enough to
follow top-to-bottom with no gaps.

- ✅ = done and verified · 🟡 = partially done · ⬜ = not started
- Each phase lists: **goal → prerequisites → tasks → how to verify → done when**.
- Deeper detail lives in the sibling docs ([BRD](01-BRD.md), [SRS](02-SRS.md),
  [TRD](03-TRD.md), [Architecture](04-ARCHITECTURE.md), [Agent](05-AGENT.md),
  [Rendezvous](06-RENDEZVOUS.md), [Protocol](07-PROTOCOL-API.md),
  [Data model](08-DATA-MODEL.md), [Security](09-SECURITY.md)).

---

## 0. The product in one line

An iPhone app that pairs once with a small daemon on your Raspberry Pi and then
lets you — privately, from anywhere — see its health, open a shell, run safe
actions, get alerts, and view its screen. Only the phone and the Pi hold the keys.

Three components: **Client** (iOS/React Native), **Agent** (Rust, on the Pi),
**Rendezvous** (relay, for internet access).

---

## 1. Status snapshot (today)

| Area | State |
|---|---|
| Product design & docs (BRD/SRS/TRD/architecture/security/data) | ✅ Written in `planning/` + `docs/` |
| Client app — all screens, navigation, Windows-App visual style, royal-purple theme | ✅ Built (`client/`) |
| Client — RDP-style connect flow (sign-in, save credentials, remote session) | ✅ Built |
| Client — widgets gallery (35 designs), alerts, rule editor w/ backtest, diagnostics | ✅ Built |
| Client — unit tests | ✅ 95 Jest tests green + `tsc --noEmit` clean |
| Client — native standalone build (not Expo Go) | 🟡 Was built on a macOS host; **not reproducible from the Pi** (no Xcode; `client/ios/` isn't in the repo) |
| Agent — Rust daemon: sampler + local HTTP/WS API + PTY shell + bearer auth | ✅ Built, **runs on the Pi 5** |
| Client ↔ Agent real transport | ✅ Built + verified end-to-end (facts, telemetry stream, shell echo) |
| Real telemetry on a physical Pi | ✅ **Verified on the Pi 5 / Trixie** — real temp, CPU, mem, disk, net, load, uptime |
| Agent — SQLite history + retention + downsampling + coverage | ✅ Phase 2 |
| Agent — allow-listed actions + privileged root helper | ✅ Phase 2, verified end-to-end incl. refusals |
| Agent — rules engine + persisted alert history + backtest | ✅ Phase 2 |
| Agent — `agent.toml` config with hot reload, `--diagnostics` | ✅ Phase 2 |
| Agent — tests | ✅ 118 `cargo test` (93 unit + 17 API + 8 helper), fmt + clippy clean |
| Client — actions/rules/alerts/history pointed at the real endpoints | ✅ Phase 2 |
| Agent — shell in its own systemd unit + reattach after a drop | ✅ Verified on the Pi 5 (same PID across a socket kill) |
| Client — Diagnostics screen tells the truth about a real Pi | ✅ Reads the Agent's `/diagnostics`; no fabricated crypto or byte counters |
| Requirement → test traceability | ✅ [12-TRACEABILITY](12-TRACEABILITY.md), every cited test name verified to exist |
| Agent — real identity: X25519 keypair, fingerprint, trusted devices | ✅ Verified on the Pi 5 (stable across restarts, key `0600`) |
| Noise IK session crypto | ✅ Built & tested (MITM, replay, tamper, reorder, rekey) — **not yet carrying traffic** |
| Rendezvous service (signalling + relay + wake, zero-knowledge) | ✅ Built & tested, incl. **RDV-4**; needs a VPS to be useful |
| CI | ✅ GitHub Actions: client typecheck+test, Agent + Rendezvous fmt/clippy/test, aarch64 cross-build, shellcheck |
| On-device iOS build (real iPhone, not the simulator) | ⬜ Needs a macOS host — see P-2/P-3 |
| Internet access + end-to-end encryption + Rendezvous | ⬜ Phase 3 |
| Push notifications + Home/Lock widgets (real) | ⬜ Phase 4 |
| Remote desktop (real screen streaming) | ⬜ Phase 5 |
| Hardening, security review, App Store release | ⬜ Phase 6 |

**Net:** the Agent is now a real system of record running on the Pi — it stores
history, runs allow-listed actions (privileged ones via a separate root helper),
and owns alerts — and the client drives all of that over the LAN. What remains is
internet access + E2EE, notifications, the real desktop, and release. Every one of
those is blocked on something outside this repo (a VPS, a macOS host, an Apple
account); see §2.

---

## 2. Prerequisites (one-time setup)

✅ **P-1 Hardware/OS confirmed** — **Raspberry Pi 5 Model B Rev 1.1**, **Debian 13
(Trixie)**, aarch64. Confirmed by reading the machine itself, not by asking.
Storage location: the store defaults to `~/.local/share/raspberry-agent/metrics.db`
on the boot disk and is relocatable with one line in `agent.toml`
(`[storage] path = "/mnt/ssd/metrics.db"`), so this no longer blocks anything.

🟡 **P-2 Dev machines** — two different ones, and it matters:
- *The Pi 5 itself* (where this work happens): Node 22, npm, Rust stable. Enough
  for the Agent, the client's typecheck/tests, and CI. **No Xcode, so the iOS app
  cannot be built or run from here.**
- *A macOS host*: needed for `expo run:ios`, the on-device build, WidgetKit
  (Phase 4) and submission (Phase 6). The earlier claim that this was "all
  present" described a macOS session, not this environment.

⬜ **P-3 Apple Developer account** — needed for on-device install and the App
Store (Phase 6). A free account is enough to run on your own iPhone.

⬜ **P-4 A small VPS** — needed only for Phase 3 (Rendezvous). Not before.

---

## 3. The phases

### Phase 0 — Foundations ✅ DONE
**Goal:** repo, tooling, design, and a runnable client shell.
- ✅ Monorepo: `client/`, `agent/`, `planning/`, `docs/`.
- ✅ Client scaffolded (Expo SDK 57 + TS), design tokens, navigation, component library.
- ✅ Simulated data layer so the UI is fully explorable.
- ✅ Jest + CI-able tests; native build path (`expo run:ios`).
**Verify:** app runs on the simulator; `npm test` green. **Done.** ✅

### Phase 1 — LAN MVP: real telemetry + shell ✅ (code complete & verified; awaiting your Pi to run on hardware)
**Goal:** the app shows your Pi's *real* numbers and opens a *real* shell, on the
same Wi-Fi.
**Prereq:** P-1 (Pi reachable on the LAN).
- ✅ Agent sampler (temp, CPU, memory, disk, network, load, uptime) from `/proc`+`/sys`.
- ✅ Agent local HTTP/WS API: `/health /agent /snapshot /series /actions`, `WS /telemetry`, `WS /shell`, bearer-token auth, prints a pairing QR.
- ✅ Client real transport (`localTransport`) + real/sim controller (`transport.ts`).
- ✅ "Connect to a Pi on my network" (manual ip/port/token or scan the Agent QR) → verify → pair → connect.
- ✅ Shell screen drives the **real** PTY over `WS /shell` when the Agent is real (ANSI-stripped renderer); demo stays simulated.
- ✅ Chart history reads the **real** `/series` (via `useSeriesHistory`) when connected to a real Agent; demo stays simulated.
- ✅ Agent build guide + one-line `install.sh` (systemd user service) for **Pi 5 / Raspberry Pi OS 64-bit**.
- ✅ `app.json` NSAllowsLocalNetworking so the native build reaches the LAN Agent.
- ✅ Verified end-to-end against the live Agent: facts, telemetry stream, shell echo, and `/series` history all confirmed over the wire.
- ✅ **On the hardware:** the Agent runs on the Pi 5 (Trixie) and serves real
  numbers — verified live: `Raspberry Pi 5 Model B Rev 1.1`, real temp/CPU/mem/
  disk/net/load/uptime over `/snapshot`, `/telemetry` and `/series`.
- ⬜ **On a real iPhone:** still needs a macOS host (`npx expo run:ios --device`).
  The simulator build was done earlier on macOS; it cannot be reproduced here.
**Verify:** open the app → tap your Pi → sign in → see live temperature/CPU that
change when you load the Pi; open the shell and run `htop`/`vcgencmd measure_temp`.
**Done when:** real metrics + a working shell from the phone on the LAN. — *Agent
side done and verified on hardware; the phone-side confirmation needs a macOS
build host.*

### Phase 2 — Storage, actions, alerts ✅
**Goal:** real history charts, run allow-listed actions, alerts fire on the Pi.
**Prereq:** Phase 1 running on the Pi. ✅
- ✅ Agent: SQLite time-series store (`src/store.rs`) — batched writes (WAL,
  one transaction per ~minute for SD endurance), 1 m/10 m/1 h rollup tiers rolled
  by a scheduled compactor, per-tier retention, and **coverage intervals** so a
  gap is reported as a gap. Queries name the tier that answered and report how
  much of the window had no data (`stats.excludedMs`) instead of averaging over it.
- ✅ Agent: action runner (`src/actions.rs`) + the **privileged root helper**
  (`src/bin/helper.rs`, installed separately by `install-helper.sh`). The network
  only ever sends an *id*; the command comes from `agent.toml`. The helper
  re-validates ids against its own root-owned copy of the allow-list, pins the
  caller's uid via `SO_PEERCRED`, and audits every request including refusals.
  Ships `restart-agent`, `clear-apt-cache`, `apt-upgrade`, `reboot`, `shutdown`.
- ✅ Agent: rules engine (`src/rules.rs`) — a faithful port of the client's
  dwell/fire/peak/resolve machine and backtest, with matching titles; alert
  history persisted and **not deletable from the client** (there is no route).
- ✅ Agent: real `agent.toml` (§8) with validation + hot reload (invalid → last
  good kept), `/diagnostics` and a `--diagnostics` dump.
- ✅ Client: actions, rules, alerts and chart history all go to the real
  endpoints via `src/net/transport.ts`; the simulation is used only for the demo
  Pi. A rule is stored locally only once the Pi accepts it; an action that did not
  run is reported as an error, never as a success; the rule editor's backtest is
  computed by the Pi over its own samples and says how much history it had.
- ✅ Client: `MetricChart` plots against the **time** axis and breaks the line
  across gaps, so an outage no longer renders as a straight line through it.
**Verified on the Pi 5:** history survives restarts with the real gaps between
runs preserved (3 coverage intervals, `excludedMs` matching); a rule created from
the API fired and recorded its peak; a backtest over stored samples returned the
expected span; a privileged action ran through the helper while an unknown id and
a smuggled `command` field were both refused. 70 `cargo test` + 78 Jest green.
**Then closed in a follow-up pass (all verified on the Pi 5):**
- ✅ The shell now runs in a transient systemd user unit (`systemd-run --user
  --pty`), so `sudo` and `/usr` behave as on the console. When that isn't
  available the Agent falls back and *says so* in the attach message and in the UI.
- ✅ **PTY reattach.** A dropped transport no longer kills the shell: the PTY is
  held for `shell_grace_s`, output produced while detached is replayed, and the
  client resumes with `?session=<id>`. Verified live — the same shell PID before
  and after a hard socket kill, a second client refused rather than interleaved,
  and a stale id starting a fresh shell.
- ✅ Shell sessions are killed (units and all) on Agent shutdown; **`SIGTERM` is
  now handled**, so `systemctl stop` flushes the store instead of dropping the
  last minute of history.
- ✅ Charts state their resolution ("1-hour averages") and how much of the range
  the Pi has no data for.
- ✅ `MetricDetail` shows the **Agent's** min/avg/max/p95 — computed over raw
  samples with gaps excluded — instead of recomputing them from rollup averages.
- ✅ FR-043: the shell is gated behind biometric confirmation when the setting is
  on. It was specified as mandatory and was being ignored.
- ✅ The Diagnostics screen no longer reports `Noise_IK`, forward secrecy and
  per-channel byte counters for a plain-HTTP connection that has none of them.

**Still open from Phase 2 (see [12-TRACEABILITY](12-TRACEABILITY.md)):** gaps break
the chart line but are not drawn as hatched bands (FR-026); action progress is
reported on completion rather than streamed (FR-062); no performance measurements
(NFR-001..003).

### Phase 3 — Internet + end-to-end encryption 🟡 (the service is built; the two ends are not)
**Goal:** reach the Pi from anywhere (cellular), no port-forwarding, fully E2EE.
**Prereq:** P-4 (a VPS); Phase 2.
- ✅ Build the **Rendezvous** service (signalling + relay + push table) — [spec](06-RENDEZVOUS.md),
  code in [`rendezvous/`](../rendezvous). Zero-knowledge by construction: it routes
  opaque JSON and relays opaque bytes, holds one table of `(rendezvous_id,
  apns_token_hash, wake_secret_hash, last_seen_at)`, and has no key to decrypt
  anything with. Per-peer relay quotas and frame caps; `/wake` authenticated by a
  per-pair secret, with the same `403` for a wrong secret and an unknown pair so it
  can't be used to enumerate ids. 37 tests; verified live over real sockets.
  **A VPS is still needed to run it anywhere useful — building it did not unblock
  remote access on its own.**
- ⬜ Agent + client: outbound connection to Rendezvous; ICE; WebRTC DataChannel; **Noise IK** session over it; relay fallback.
- ⬜ Real pairing ceremony: QR → handshake → fingerprint (hex + 6 words) → biometric → trust record (replaces the LAN token).
- ✅ **Agent identity** (`src/identity.rs`): an X25519 static keypair generated on
  first run and persisted `0600` (a world-readable key file is *refused*, with the
  `chmod` to fix it); the fingerprint derived as `SHA-256(pubkey)[..16]` and
  rendered as hex + six words by the *same algorithm the client uses*, pinned
  against the client's own test vector so the two screens cannot disagree; a
  persistent trusted-device set; pairing offers with a nonce and a 10-minute
  expiry, refused outright while the Pi's clock is unset (TC-1). `Debug` is
  hand-written so a panic or log line can never print the private key.
- ✅ **Noise IK** (`src/noise.rs`): `Noise_IK_25519_ChaChaPoly_BLAKE2s`, with tests
  for the properties that matter — an impostor cannot complete the handshake, a
  client holding the wrong Agent key fails, the Agent learns the caller's key
  *before it replies* so an untrusted device can be dropped, and tampering, replay,
  reordering and cross-session messages are all rejected. **It carries no traffic
  yet**: the Agent still serves plain HTTP.
- 🟡 Security tests: a dump of the Rendezvous store has **no** plaintext — ✅ **RDV-4 done**
  (`rendezvous/tests/zero_knowledge.rs` drives a realistic session carrying a hostname,
  key-shaped strings, telemetry, alert text and shell output, then asserts on the
  structured dump *and the raw database file*; checked to genuinely fail when the
  property is broken). MITM-at-pairing and un-trusted-key rejection wait on the
  handshake below. The *cryptographic* half of MITM-at-pairing is done and tested
  (`noise::a_man_in_the_middle_cannot_complete_the_handshake`); what is missing is
  the client running it and the UI aborting on a mismatch.
**Verify:** turn off Wi-Fi, connect over cellular; deliberately mismatch the fingerprint and confirm it aborts.
**Done when:** connect from any network, E2EE, no inbound port on the Pi.
**Where it stands:** three of the four pieces exist — the broker, the Agent's
identity, and the Noise session — each tested. What is missing is the *wiring*: the
Agent dialling out to the Rendezvous, the client doing the same and running the
handshake, and the pairing ceremony replacing the bearer token. The client half
needs a macOS host as well as a VPS, because WebRTC in React Native is a native
module that cannot be built or run from the Pi.

**A correction made in this pass.** The app used to record a LAN-paired Pi as
`verifiedAt: now` with a zero-filled fingerprint, and log "handshake complete" on
a transport that has no handshake. It now stores the Agent's **real** fingerprint
and records the Pi as **not verified**, because over plain HTTP that identity is
only asserted. The Agent says the same thing in its own startup output and in
`/agent` (`provenByHandshake: false`).

### Phase 4 — Notifications + widgets ⬜
**Goal:** get told when something's wrong even when the app is closed; Home/Lock widgets.
**Prereq:** Phase 3 (Rendezvous can push).
- ⬜ APNs empty-wake via Rendezvous; a Notification Service Extension composes the alert text **locally** (payload carries no content).
- ⬜ Native WidgetKit extension (added to `client/ios`) rendering the chosen widget designs with a documented staleness contract.
**Verify:** trigger an alert with the app closed → phone shows a locally-composed notification; add a widget → it shows fresh-with-age data.
**Done when:** background alerts + at least one working Home and Lock widget.

### Phase 5 — Remote desktop ⬜
**Goal:** see and drive the Pi's actual screen.
**Prereq:** P-1 (Pi model — encoder choice); Phase 3.
- ⬜ Agent: screen capture (screencopy/portal), H.264 software encode (codec/licence decided — likely OpenH264), the `screen` channel; a user-session capture unit.
- ⬜ Agent: input injection via `uinput`; the `input` channel.
- ⬜ Client: replace the simulated remote-desktop view with the real video; gesture→input mapping; quality/bitrate controls (changes reported, never silent).
**Verify:** the Pi's desktop streams and responds to taps; changing quality shows a notice.
**Done when:** real, drivable remote desktop (default 720p, adaptive).

### Phase 6 — Hardening, review, release ⬜
**Goal:** shippable, safe, on the App Store.
**Prereq:** Phases 1–5 (or the agreed release scope).
- ⬜ systemd hardening on the Agent; signed auto-update channel; restrictive key/config perms.
- ⬜ Full security review against [Security](09-SECURITY.md); external review before release.
- ⬜ Accessibility + performance passes; multi-Pi polish.
- ⬜ App Store assets, privacy nutrition labels, TestFlight beta, submission.
- ⬜ Rendezvous prod hosting: TLS, monitoring, rate limits.
**Verify:** clean security review; TestFlight build passes on real devices; App Review approves.
**Done when:** released.

---

## 4. Cross-cutting workstreams (run throughout)

- ✅ **Testing:** client Jest 95 green; Agent 81 `cargo test` — store
  tiers/retention/coverage, the rules machine mirroring the client's cases, the
  shell registry and reattach, the HTTP API, and the helper's refusals. Every
  in-scope `FR`/`NFR` is mapped to a named test (or an explicit "not met") in
  [12-TRACEABILITY](12-TRACEABILITY.md), as [SRS](02-SRS.md) §4 requires.
- ✅ **CI:** `.github/workflows/ci.yml` — client typecheck + Jest; Agent
  `fmt --check` + `clippy -D warnings` + `cargo test --all-targets`; an
  `aarch64-unknown-linux-gnu` cross-build of both binaries (uploaded as an
  artifact); shellcheck on the installers. Rendezvous is added in Phase 3.
- ✅ **Observability:** the Agent logs through `tracing` and exposes
  `/diagnostics` + `--diagnostics`; the client's Diagnostics screen reads them and
  shows the Agent version, config source, store size, oldest sample, helper
  presence and live shell sessions — refreshed every 5 s, with "—" where a fact
  genuinely isn't available rather than a plausible substitute.
- ✅ **Docs:** this plan, `agent/README.md` and the root README reflect what is
  actually built as of Phase 2.
- ✅ **Honesty invariants (never regress):** held and tested — no interpolation
  (charts break across gaps; the store never invents a sample), the rollup tier and
  uncovered time are stated under the chart, stats come from the Agent so they
  exclude gaps, destructive actions still four-gated, an action that did not run is
  reported as an error, and the Diagnostics screen no longer claims encryption the
  LAN transport does not have. **The one remaining lie was in Diagnostics and is
  fixed**; the [traceability doc](12-TRACEABILITY.md) ends with the list of things
  that are still not true.

---

## 5. Definition of done (whole project)

From an iPhone, privately and from anywhere, the owner can: glance and know the
Pi is healthy and reachable; open a real shell and fix something; run safe
actions with the right confirmations; be alerted when the Pi overheats or a disk
fills; see the Pi's desktop; and trust that every number on screen is true —
with the app shipped on the App Store and the Agent installable in one line.

---

## 6. Command reference

```sh
# Client — anywhere (typecheck + tests). Runs fine on the Pi.
cd client
npm install
npx tsc --noEmit                                  # typecheck
npm test                                          # 95 Jest tests

# Client — iOS build. macOS + Xcode only.
npx expo run:ios --device "iPhone 16 Pro Max"      # native build (no Expo Go)
npx expo start --ios                              # JS-only iteration

# Agent (on the Pi)
cd agent
source "$HOME/.cargo/env"
cargo test                                        # 118 tests (unit + API + helper)
cargo fmt --check && cargo clippy --all-targets -- -D warnings
cargo run                                         # prints pairing QR; serves the API
./target/debug/raspberry-agent --diagnostics      # support dump, no listener

# Rendezvous (on a VPS; runs anywhere for tests)
cd rendezvous
cargo test                                        # 37 tests, incl. RDV-4
RDV_SALT=<pin-this> RDV_BIND=0.0.0.0:8080 cargo run --release

./install.sh                                      # systemd --user service
sudo ./install-helper.sh                          # the root helper (privileged actions)

# Config + data on the Pi
#   ~/.config/raspberry-agent/agent.toml           actions, rules, storage (hot-reloaded)
#   ~/.local/share/raspberry-agent/metrics.db      history  ([storage] path to relocate)
#   /etc/raspberry-agent/agent.toml                the helper's own root-owned allow-list

# Connect the app to a real Agent
#  App → (add) → "Connect to a Pi on my network" → enter ip / port / token
#  (the Agent prints these on start), or scan its QR.
```

## 7. Immediate next actions (in order)

1. ✅ Pi model + OS confirmed (Pi 5, Trixie) — read from the machine.
2. ✅ Agent built and running on the Pi; real telemetry, history, actions, rules.
3. ✅ Shell + chart history driven by the real channels on a real Agent.
4. ✅ Phase 2 complete (SQLite store → actions + root helper → rules/alerts).
5. ⬜ **You:** on a macOS host, `cd client && npx expo run:ios --device "<iPhone>"`,
   then connect to this Pi over Wi-Fi to confirm Phase 1–2 from the phone itself.
   Everything up to that point is verified from the Pi side.
6. ⬜ **You:** if you want privileged actions (reboot / apt upgrade), run
   `sudo agent/install-helper.sh` on the Pi and read
   `/etc/raspberry-agent/agent.toml` first — that file is the whole blast radius.
7. ⬜ **You:** a VPS, to deploy the Rendezvous. The service is written and tested;
   it just has nowhere to run. `RDV_SALT` must be pinned there, and TLS terminated
   in front of it.
8. ⬜ Then the rest of Phase 3, in this order: Agent outbound connection to the
   Rendezvous (buildable from here) → carry the **existing** Noise session over it
   → client outbound + WebRTC (**needs macOS**) → the pairing ceremony replacing the
   bearer token, at which point a Pi can finally be recorded as *verified*.
