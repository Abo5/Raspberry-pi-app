# Raspberry App

Private, secure remote **monitoring and control of a Raspberry Pi from an
iPhone** — live telemetry, an interactive shell, allow-listed actions, alerts,
widgets, and a remote-desktop-style connect flow. Only your phone and your Pi
hold the keys; no cloud account owns your data.

Styled after Microsoft's "Windows App": pure-black canvas, bloom-wave device
cards, a floating pill tab bar, and a royal-purple accent.

---

## Repository layout

| Path | What it is | Status |
|---|---|---|
| [`client/`](client) | The iOS app — React Native (Expo SDK 57) + TypeScript. | ✅ Built. Drives a **real** Agent when one is paired; the demo Pi stays simulated. 95 tests. |
| [`agent/`](agent) | The Pi daemon — Rust. Real metrics, SQLite history, allow-listed actions (privileged ones via a separate root helper), rules/alerts, PTY shell. | ✅ Phases 1–2, **running and verified on a Pi 5 / Trixie**. 118 tests. |
| [`rendezvous/`](rendezvous) | Zero-knowledge broker so the phone reaches the Pi from anywhere — signalling, relay, contentless wake push. | ✅ Built & tested (37 tests incl. RDV-4). Needs a VPS to run; the Agent/client ends of Track B are not built yet. |
| [`planning/`](planning) | Current, implementation-ready docs: BRD, SRS, TRD, architecture, agent/rendezvous specs, protocol, data model, security, plan, local-MVP guide. | ✅ |
| [`docs/`](docs) | The original deep-design specification (threat model, wire framing, design system) — reference. | ✅ |

## What the app does today

- **Devices** home — your paired Pis as bloom-wave cards; tap to connect.
- **Sign-in flow** — RDP-style: enter username/password (or save them and never
  be asked again), then connect straight into a remote session.
- **Monitor** — live dashboard: CPU, SoC temperature, memory, disk, network,
  with sparklines, a disk gauge, and a temperature chart with 80/85 °C
  thresholds; metric-detail screens with history + stats.
- **Control** — remote shell (interactive terminal), allow-listed actions with a
  four-gate destructive-confirmation flow, and a reboot watch that advances on
  real events.
- **Alerts** — rules with a live "would have fired N times" backtest, an alerts
  list, and detail with the data behind each fire.
- **Widgets** — a gallery of 35 Home/Lock-Screen widget designs.
- **Settings** — security, appearance, data & retention, diagnostics.

> **What is real and what is not.** Paired with an Agent on your network, the app
> shows that Pi's real telemetry and history, opens a real shell, runs the real
> allow-listed actions, and reads alerts the Pi itself evaluated. Still simulated:
> the **remote-desktop stream** (Phase 5), **push notifications and widgets**
> (Phase 4), and the built-in **demo Pi** — which exists so the UI is explorable
> without hardware, and is labelled as a demo. Reaching the Pi from outside your
> LAN needs Phase 3. See [`planning/MASTER-PLAN.md`](planning/MASTER-PLAN.md) for
> exactly where the line is.

## Run the app (iOS Simulator)

Building the app needs **macOS with Xcode**. Typechecking and testing it does not.

```sh
cd client
npm install
npx tsc --noEmit                                 # typecheck   (anywhere)
npm test                                         # 95 Jest tests (anywhere)
npx expo run:ios --device "iPhone 16 Pro Max"    # native build (macOS only)
npx expo start --ios                             # JS-only iteration (macOS only)
```

## Run the Agent (on the Pi)

```sh
cd agent
cargo run                    # prints a pairing QR { ip, port, token } and serves the API
./install.sh                 # or: install it as a systemd --user service
sudo ./install-helper.sh     # optional: the root helper for privileged actions
```

Then in the app: **add a device → "Connect to a Pi on my network"** → scan the QR
or type the ip / port / token. Full endpoint list and configuration:
[`agent/README.md`](agent/README.md).

## Principles

1. **End-to-end encrypted** (Track B) — no server-side plaintext, ever.
2. **No inbound ports** on the Pi in the final product (the LAN MVP is the one
   documented exception).
3. **Explicit trust** — pairing with a verified key fingerprint.
4. **The Pi is the source of truth** — history and config live on the Pi.
5. **Degrade, never fake** — gaps and staleness are always shown honestly.

## Roadmap (short)

✅ P1 LAN MVP (real telemetry + shell) → ✅ P2 storage + actions + alerts → ⬜ P3
internet + E2EE + Rendezvous *(needs a VPS)* → ⬜ P4 push + widgets *(needs macOS +
an Apple account)* → ⬜ P5 remote desktop → ⬜ P6 hardening + release.

The single sequential plan, with what is done and what each remaining phase needs,
is [`planning/MASTER-PLAN.md`](planning/MASTER-PLAN.md).

## License

MIT — see [LICENSE](LICENSE).
