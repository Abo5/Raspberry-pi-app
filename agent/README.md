# Raspberry App — Agent

The daemon that runs on your Raspberry Pi. It samples real metrics, stores their
history, runs a fixed list of allow-listed actions, evaluates alert rules, and
serves an interactive shell — over a local HTTP/WebSocket API the iOS app
connects to.

**Phase 2 (LAN, with storage/actions/alerts).** Verified on **Raspberry Pi 5 /
Debian 13 (Trixie)**; also runs on a Pi 4 and on Raspberry Pi OS.

Two binaries:

| Binary | Runs as | Job |
|---|---|---|
| `raspberry-agent` | your user (systemd `--user`) | everything: sampling, history, API, shell, rules |
| `raspberry-agent-helper` | **root** (system service, optional) | executes only the actions marked `privileged` in its own root-owned allow-list |

The split is the point: the Agent never runs as root, and the helper never accepts
a command — only an action *id* it looks up itself.

## Quickest path — build & run on the Pi

```sh
# 1) install Rust (once)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"

# 2) get this folder onto the Pi (git clone the repo, or scp the agent/ dir)
cd agent

# 3) run it
cargo run --release
```

On start it prints a **pairing QR** and a line like:

```
Or enter by hand:  192.168.1.42:8443   token: ABCD…
```

In the app: **add a device → "Connect to a Pi on my network"** → scan the QR, or
type the ip / port / token.

## Install as a service (recommended)

```sh
./install.sh                 # the Agent: systemd --user service, starts at boot
sudo ./install-helper.sh     # optional: the root helper for privileged actions
```

`install.sh` builds a release binary, installs the **systemd user service**
(`raspberry-agent`) with lingering enabled, and prints the connection details.

`install-helper.sh` installs the root service. **Read
`/etc/raspberry-agent/agent.toml` before starting it** — the commands marked
`privileged = true` in that file are exactly what you are granting root to run,
and nothing else. It also adds your user to the `raspberry-agent` group (which
gates the socket), so log out and back in afterwards.

Manage them:

```sh
systemctl --user status  raspberry-agent
journalctl --user -u raspberry-agent -f     # logs (incl. the pairing QR)
systemctl status raspberry-agent-helper
journalctl -u raspberry-agent-helper -f
sudo systemctl disable --now raspberry-agent-helper   # revoke the privileged half
```

Without the helper, privileged actions are reported to the app as **unavailable,
with the reason** — they are never silently skipped or faked.

## Configuration — `agent.toml`

Read from the first of: `$AGENT_CONFIG` · `/etc/raspberry-agent/agent.toml` ·
`~/.config/raspberry-agent/agent.toml`. A starter file is written on first run.
**Hot-reloaded** — a change is picked up within ~5 s; an invalid file leaves the
running configuration alone and logs why. (`bind_addr` needs a restart.)

```toml
[agent]
name = "pi5-livingroom"
bind_addr = "0.0.0.0:8443"
sampling_interval_s = 5
log_level = "info"

[storage]
# Point this at an SSD to spare the SD card. Relative paths resolve
# against ~/.local/share/raspberry-agent/.
path = "metrics.db"
raw_retention_days = 90
rollup_1m_retention_days = 90
rollup_10m_retention_days = 365
rollup_1h_retention_days = 730
compact_interval_s = 300

[[actions]]
id = "restart-pihole"
category = "Services"
name = "Restart Pi-hole"
command = "systemctl restart pihole-FTL"
expected_duration_s = 4
destructive = false
drops_tunnel = false
privileged = true          # → routed through the root helper
confirm_text = "DNS is unavailable for a few seconds."

[[rules]]                  # seeded once, then owned by the app
id = "temp-warning"
series_key = "cpu.temp_c"
op = "above"               # above | below
threshold = 75.0
dwell_s = 120.0
severity = "warning"       # info | warning | critical
```

Environment overrides (handy for one-off runs): `AGENT_NAME`, `AGENT_BIND`,
`AGENT_INTERVAL_S`, `AGENT_TOKEN`, `AGENT_CONFIG`, `AGENT_STATE_DIR`.

State lives in `~/.local/share/raspberry-agent/`: `metrics.db` (history),
`token` (pairing token, `0600`, stable across restarts), `identity.key` (the
X25519 static key, `0600` — the Agent refuses to start if it is readable by anyone
else), `trusted-devices.json`, `shell-audit.log`.

## Identity and fingerprint

On first run the Agent generates a static keypair and prints its fingerprint:

```
This Pi's fingerprint:  5527 8CE0 417D 58D1 83E4 D8A4 93AD 7E80
                        quiver · quartz · falcon · anchor · velvet · yarrow
```

The app shows the same words for the same Pi — both sides derive them from the
public key by the same algorithm, so a mismatch means you are not talking to the
Pi you think you are.

**Over the LAN transport this is shown, not proved.** There is no handshake here,
so anything on your network could claim that identity; `/agent` reports
`provenByHandshake: false` and the app records the Pi as *not verified*. The
Noise IK session that proves it is implemented and tested (`src/noise.rs`) but
does not carry traffic yet — that lands with the Rendezvous transport.

## What it serves

Every route requires `Authorization: Bearer <token>` (or `?token=` for WebSockets).

| Route | Returns |
|---|---|
| `GET /health` | version, name, uptime |
| `GET /agent` | model, OS, version, and a `capabilities` map — what this build can actually do |
| `GET /snapshot` | the latest sample of every series (503 before the first one) |
| `GET /series?key=&from=&to=&maxPoints=` | samples, **which rollup tier answered**, coverage intervals, and stats incl. `excludedMs` |
| `GET /coverage?from=&to=` | the spans the Agent really had data for |
| `GET /actions` · `POST /actions/:id/run` | the allow-list (with `available` + reason) and its outcome |
| `GET /rules` · `PUT /rules/:id` · `DELETE /rules/:id` | alert rules, owned by the Pi |
| `GET /alerts` · `POST /alerts/:id/ack` · `POST /alerts/:id/snooze` | alert history — deliberately **no delete** |
| `POST /backtest` | spans a candidate rule *would* have fired over, plus the history it was tested against |
| `GET /diagnostics` | store counts, config source, helper presence, running action |
| `WS /telemetry` · `WS /shell` | snapshot stream · interactive PTY |

Also `raspberry-agent --diagnostics` for a one-shot support dump (no listener).

## How history is stored

Raw samples at the sampling cadence, rolled up by a scheduled compactor into
1-minute, 10-minute and 1-hour tiers, each with its own retention. Writes are
**batched** — one transaction per ~minute of samples, WAL, `synchronous=NORMAL` —
because this usually lives on an SD card.

Two properties the code goes out of its way to keep:

- **Nothing is invented.** A query returns the samples that exist plus the
  *coverage intervals* the Agent actually sampled, so the app can draw a gap as a
  gap. Stats exclude uncovered time and report how much they excluded.
- **A query says how coarse it is.** Ask for a wide range and a rollup tier
  answers, with `rollup`/`resolutionS` and per-bucket `vMin`/`vMax` in the reply.

## Tests

```sh
cargo test                                            # 118 tests
cargo fmt --check && cargo clippy --all-targets -- -D warnings
```

`tests/api.rs` drives the real router over HTTP; `tests/helper.rs` starts the real
helper on a real socket and checks what it *refuses* (unknown id, an action not
marked privileged, a smuggled `command` field, malformed input) as well as what it
runs. The rules tests mirror the client's Jest cases one-for-one, so the app's
backtest preview and the Agent's live rule cannot drift apart.

## Security note

The LAN listener serves plain HTTP on your local network with a bearer token —
good enough for a trusted home network, and the one deliberate exception to "no
inbound ports". Phase 3 replaces it with an outbound, end-to-end-encrypted
connection via the Rendezvous relay. See
[`../planning/09-SECURITY.md`](../planning/09-SECURITY.md).

Remote shell sessions do **not** appear in `who`/`w`/`last` (PAM and utmp are
bypassed). `shell-audit.log` is the record that replaces them, and it is not
optional.

## Cross-compiling (optional)

Building on the Pi is simplest. CI also produces `aarch64` binaries on every
push. To cross-compile locally from macOS use [`cross`](https://github.com/cross-rs/cross):

```sh
cargo install cross
cross build --release --target aarch64-unknown-linux-gnu
scp target/aarch64-unknown-linux-gnu/release/raspberry-agent pi@<pi-ip>:~
```

Then `./install.sh --binary ~/raspberry-agent` on the Pi.
