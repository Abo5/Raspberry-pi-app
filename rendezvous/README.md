# Raspberry App — Rendezvous

The broker that lets the phone reach the Pi **from any network, with no inbound
port on the Pi**. It runs on a small VPS.

It is deliberately dumb, and that is the product requirement, not a shortcut:

- It **matches** a phone with its Pi by an opaque `rendezvous_id`.
- It **passes signalling through untouched** so the two can try a direct path.
- It **relays opaque frames** when a direct path is impossible.
- It can send a **contentless wake push**.

What it cannot do is the point. It never terminates or inspects the end-to-end
encrypted session, never stores telemetry, keys, fingerprints or alert text, and
keeps exactly one durable table.

> **Status.** The service is built and tested, including RDV-4. The *other* halves
> of Phase 3 — the Agent and client dialling out to it, ICE/WebRTC, the Noise IK
> session and the real pairing ceremony — are **not** built yet. On its own this
> service does not give you remote access; see
> [`../planning/MASTER-PLAN.md`](../planning/MASTER-PLAN.md) §3, Phase 3.

## Run it

```sh
cd rendezvous
cargo run --release
```

| Variable | Default | Meaning |
|---|---|---|
| `RDV_BIND` | `0.0.0.0:8080` | listen address |
| `RDV_DB` | `rendezvous.db` | the one durable table |
| `RDV_SALT` | *generated* | hashing salt — **set this in production**, or a restart invalidates every push registration |
| `RDV_MAX_AGE_DAYS` | `90` | prune pairs nobody has touched |

Terminate TLS in front of it (Caddy, nginx, or your load balancer). This process
speaks plain HTTP on purpose: the deployment owns the certificate, which is also
what makes it easy to self-host.

## API

### Signalling + relay — `GET /ws`

Text frames are JSON control messages; binary frames are opaque relay payload.

```jsonc
// → register first; nothing else is accepted before it
{"type":"register","role":"agent"|"client","rendezvous_id":"…"}
{"type":"registered","ok":true,"peer_present":false}   // ←

{"type":"peerstate","present":true}                    // ← the other end came or went

{"type":"offer","sdp":{…}}      // ↔ relayed verbatim, never parsed
{"type":"answer","sdp":{…}}     // ↔
{"type":"ice","candidate":{…}}  // ↔

{"type":"relayrequest"}         // → give up on a direct path
{"type":"relayready"}           // ← sent once BOTH ends have asked
// then: binary frames are forwarded to the other end, byte for byte

{"type":"error","code":"E-05xx","message":"…"}         // ←
{"type":"bye"}                                          // →
```

| Code | Meaning |
|---|---|
| `E-0301` | unrecognised message |
| `E-0501` | not registered |
| `E-0502` | the other end is not connected |
| `E-0503` | both ends must request the relay first |
| `E-0504` | frame over the size limit |
| `E-0505` | session relay allowance exhausted |
| `E-0506` | `rendezvous_id` must be 8–128 characters |
| `E-0507` | this connection is already registered |

### Push — `POST /register-push` · `POST /wake` · `POST /forget`

```jsonc
POST /register-push  {"rendezvousId":"…","apnsToken":"…","wakeSecret":"…"} → 204
POST /wake           {"rendezvousId":"…","wakeSecret":"…"}                 → 204
POST /forget         {"rendezvousId":"…","wakeSecret":"…"}                 → 204
```

`/wake` is authenticated by a **per-pair wake secret** established at pairing —
never an E2EE key. A wrong secret and an unknown pair get the *same* `403`, so
`/wake` cannot be used to discover which ids exist.

There is no field for notification content, by design: the phone composes the
text locally after fetching what it needs over its own encrypted session.

### `GET /healthz` · `GET /metrics`

Metrics are counters only — live pairs, live connections, relayed bytes, pushes
sent. Deliberately no per-pair breakdown: that would be a live copy of who is
talking to whom.

## The only durable state

One table, three meaningful columns:

| Column | Why it exists | What an operator learns |
|---|---|---|
| `rendezvous_id` | routes a wake to the right pair | an opaque random id |
| `apns_token_hash` | identifies the device to push | nothing — a salted SHA-256 |
| `wake_secret_hash` | authenticates `/wake` | nothing — a salted SHA-256 |
| `last_seen_at` | prunes stale rows | coarse activity timing |

**RDV-4 is enforced by a test**, not by assertion in a document:
`tests/zero_knowledge.rs` runs a realistic session — signalling carrying a
hostname and key-shaped strings, a relayed conversation carrying telemetry, alert
text and shell output, a push registration and a wake — and then asserts that
neither the structured dump *nor the raw bytes of the database file* contain any
of it, and that there is still exactly one table.

The test has been checked for teeth: storing the push token in the clear makes it
fail with `the dump leaked "APNS-DEVICE-TOKEN-…"`.

### The honest caveat on push tokens

Tokens are stored **hashed**, which is what keeps RDV-4 true today. A build that
actually delivers pushes needs the real token to hand to Apple, so Phase 4 must
hold it under an encryption key (KMS or equivalent) rather than a hash — at which
point what an operator can learn changes, and both `src/store.rs` and this README
have to change with it. It is written here rather than discovered later.

## Tests

```sh
cargo test        # 37 tests
cargo fmt --check && cargo clippy --all-targets -- -D warnings
```

- `src/broker.rs` — routing rules: pairing, verbatim signalling, relay gating,
  per-peer quotas, isolation between pairs, reconnect replacing a stale socket.
- `src/store.rs` — the permitted-state table, hashing, wake authorisation.
- `tests/wire.rs` — the same behaviour over real WebSockets and real HTTP.
- `tests/zero_knowledge.rs` — RDV-4.
