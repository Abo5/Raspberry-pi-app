// Real transport (Track A / LAN MVP). Talks to the Rust Agent's local HTTP/WS
// dev API (planning/07-PROTOCOL-API.md §1) and drives the same store surface the
// simulation drove, so the screens don't change.
//
// The connection state mirrors the four handshake milestones the ConnectionBanner
// renders, driven by real network events (not a timer).
import { useStore } from '../store/useStore';

export interface Endpoint {
  ip: string;
  port: string;
  token: string;
}

const S = () => useStore.getState();

let telemetryWs: WebSocket | null = null;
let rttTimer: ReturnType<typeof setInterval> | null = null;

function httpBase(ep: Endpoint) {
  return `http://${ep.ip}:${ep.port}`;
}
function wsBase(ep: Endpoint) {
  return `ws://${ep.ip}:${ep.port}`;
}

/** The Agent's cryptographic identity, as it reports it. */
export interface AgentIdentity {
  publicKey: string;
  fingerprintHex: string;
  fingerprintWords: string[];
  /**
   * False on the LAN transport: the Agent asserts this identity over plain HTTP,
   * so anything on the network could claim it. Only a completed Noise handshake
   * proves it — until then the app must show it as unverified.
   */
  provenByHandshake: boolean;
}

/** Fetch the Agent's identity facts (also validates the token). */
export async function fetchAgentFacts(ep: Endpoint): Promise<{
  name: string;
  hostname: string;
  model: string;
  os: string;
  agent_version: string;
  identity?: AgentIdentity;
  capabilities?: AgentCapabilities;
} | null> {
  try {
    const res = await fetch(`${httpBase(ep)}/agent`, {
      headers: { Authorization: `Bearer ${ep.token}` },
    });
    if (!res.ok) return null;
    return await res.json();
  } catch {
    return null;
  }
}

/** Open a live connection: milestones → telemetry stream → store snapshots. */
export async function connectLocal(ep: Endpoint): Promise<void> {
  disconnectLocal();
  S().set({ connection: { kind: 'connecting', milestone: 0 } });
  S().addEvent('INFO', `transport up (${ep.ip}:${ep.port})`);

  const t0 = Date.now();
  const facts = await fetchAgentFacts(ep);
  if (!facts) {
    S().set({ connection: { kind: 'offline', lastSeen: Date.now() } });
    S().addEvent('ERROR', 'could not reach the Agent (check ip/port/token)');
    return;
  }
  S().set({ connection: { kind: 'connecting', milestone: 2 } });
  // Not "handshake complete" — there is no handshake on this transport.
  S().addEvent('INFO', 'agent reached and token accepted');

  const ws = new WebSocket(`${wsBase(ep)}/telemetry?token=${encodeURIComponent(ep.token)}`);
  telemetryWs = ws;

  ws.onopen = () => {
    const rtt = Date.now() - t0;
    // `verified` means "this peer's identity was cryptographically proved". The
    // LAN transport has no handshake, so it is only true if the user completed a
    // verification for this Pi — never merely because the socket opened.
    const verified =
      S().agents.find((a) => a.id === S().currentAgentId)?.verifiedAt != null;
    S().set({
      connection: { kind: 'connected', path: 'direct', rttMs: rtt, verified },
      rttHistory: [...S().rttHistory, { t: Date.now(), v: rtt }].slice(-150),
    });
    S().addEvent('INFO', 'telemetry channel open');
    startRttPing(ep);
  };

  ws.onmessage = (e) => {
    try {
      const snap = JSON.parse(e.data as string);
      S().set({
        snapshot: {
          producedAt: snap.producedAt,
          receivedAt: Date.now(),
          values: snap.values ?? {},
        },
      });
    } catch {
      // ignore malformed frame
    }
  };

  ws.onerror = () => S().addEvent('WARN', 'telemetry socket error');
  ws.onclose = () => {
    if (S().connection.kind === 'connected') {
      S().set({ connection: { kind: 'offline', lastSeen: Date.now() } });
      S().addEvent('WARN', 'telemetry socket closed');
    }
    stopRttPing();
  };
}

export function disconnectLocal(): void {
  stopRttPing();
  if (telemetryWs) {
    telemetryWs.onclose = null;
    telemetryWs.close();
    telemetryWs = null;
  }
}

/** Poll /health to keep an RTT sparkline honest while connected. */
function startRttPing(ep: Endpoint) {
  stopRttPing();
  rttTimer = setInterval(async () => {
    if (S().connection.kind !== 'connected') return;
    const t = Date.now();
    try {
      const res = await fetch(`${httpBase(ep)}/health`, { headers: { Authorization: `Bearer ${ep.token}` } });
      if (!res.ok) return;
      const rtt = Date.now() - t;
      const c = S().connection;
      if (c.kind === 'connected') {
        S().set({
          connection: { ...c, rttMs: rtt },
          rttHistory: [...S().rttHistory, { t: Date.now(), v: rtt }].slice(-150),
        });
      }
    } catch {
      // transient; the WS onclose handles real drops
    }
  }, 3000);
}
function stopRttPing() {
  if (rttTimer) clearInterval(rttTimer);
  rttTimer = null;
}

/** What the Agent tells us once, when a shell attaches. */
export interface ShellAttached {
  session: string;
  reattached: boolean;
  /** The transient systemd unit the shell runs in, if it got one. */
  unit: string | null;
  /** False when the Agent had to spawn the shell outside a unit. */
  sandboxed: boolean;
}

export interface ShellHandle {
  send: (text: string) => void;
  resize: (cols: number, rows: number) => void;
  /** Detach but leave the PTY alive on the Pi for the grace period. */
  detach: () => void;
  /** End the session on the Pi now. */
  close: () => void;
}

/**
 * Open (or resume) an interactive shell over WS /shell.
 *
 * The Agent's text frames are JSON control messages and its binary frames are
 * PTY bytes, so a control message can never be printed into the terminal by
 * mistake. Pass `resumeSession` to reattach to a PTY that survived a drop.
 */
export function openLocalShell(
  ep: Endpoint,
  handlers: {
    onData: (text: string) => void;
    onClose: () => void;
    onAttached?: (info: ShellAttached) => void;
    /** Something the user needs to know, e.g. output was dropped. */
    onNotice?: (text: string) => void;
  },
  resumeSession?: string,
): ShellHandle {
  const params = new URLSearchParams({ token: ep.token });
  if (resumeSession) params.set('session', resumeSession);
  const ws = new WebSocket(`${wsBase(ep)}/shell?${params.toString()}`);
  ws.binaryType = 'arraybuffer';

  ws.onmessage = (e) => {
    const data = e.data;
    if (typeof data === 'string') {
      // Control frame. Anything unrecognised is ignored rather than printed.
      try {
        const msg = JSON.parse(data);
        if (typeof msg.session === 'string') {
          handlers.onAttached?.({
            session: msg.session,
            reattached: !!msg.reattached,
            unit: msg.unit ?? null,
            sandboxed: !!msg.sandboxed,
          });
        } else if (typeof msg.notice === 'string') {
          (handlers.onNotice ?? handlers.onData)(msg.notice);
        }
      } catch {
        // Not JSON — an older Agent sending raw text. Treat it as output.
        handlers.onData(data);
      }
      return;
    }
    // ArrayBuffer of PTY bytes → decode as UTF-8
    try {
      handlers.onData(new TextDecoder().decode(new Uint8Array(data as ArrayBuffer)));
    } catch {
      // ignore an undecodable frame rather than showing mojibake
    }
  };
  ws.onclose = handlers.onClose;

  return {
    send: (text: string) => {
      if (ws.readyState === WebSocket.OPEN) ws.send(text);
    },
    resize: (cols: number, rows: number) => {
      if (ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify({ resize: { cols, rows } }));
    },
    detach: () => ws.close(),
    close: () => {
      if (ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify({ close: true }));
      ws.close();
    },
  };
}

/** What the Agent knows how to do. Missing = an older Agent; assume nothing. */
export interface AgentCapabilities {
  series?: boolean;
  actions?: boolean;
  rules?: boolean;
  alerts?: boolean;
  privilegedHelper?: boolean;
  screen?: boolean;
  push?: boolean;
}

/** The Agent's answer to a history query, including what it is *not* telling us. */
export interface SeriesResult {
  key: string;
  /** Which tier answered: 'raw' | '1m' | '10m' | '1h'. */
  rollup: string;
  resolutionS: number;
  samples: { t: number; v: number; vMin?: number; vMax?: number }[];
  /** Spans the Agent actually had data for — everything else is a real gap. */
  coverage: { from: number; to: number }[];
  stats: {
    min: number;
    avg: number;
    max: number;
    p95: number;
    n: number;
    /** Milliseconds of the window with no data, excluded from the stats above. */
    excludedMs: number;
  } | null;
}

/** One small wrapper so every call has the same auth, parsing and failure shape. */
async function req<T>(
  ep: Endpoint,
  path: string,
  init?: { method?: string; body?: unknown },
): Promise<{ ok: true; status: number; data: T } | { ok: false; status: number; error: string }> {
  try {
    const res = await fetch(`${httpBase(ep)}${path}`, {
      method: init?.method ?? 'GET',
      headers: {
        Authorization: `Bearer ${ep.token}`,
        ...(init?.body !== undefined ? { 'content-type': 'application/json' } : {}),
      },
      ...(init?.body !== undefined ? { body: JSON.stringify(init.body) } : {}),
    });
    const text = await res.text();
    let parsed: any = undefined;
    if (text) {
      try {
        parsed = JSON.parse(text);
      } catch {
        parsed = text;
      }
    }
    if (!res.ok) {
      // The Agent explains its refusals; pass that through rather than "failed".
      const error =
        (parsed && typeof parsed === 'object' && (parsed.error as string)) ||
        (typeof parsed === 'string' && parsed) ||
        `HTTP ${res.status}`;
      return { ok: false, status: res.status, error };
    }
    return { ok: true, status: res.status, data: parsed as T };
  } catch (e: any) {
    return { ok: false, status: 0, error: e?.message ? `${e.message}` : 'could not reach the Pi' };
  }
}

/** Full history answer for one series (tier, coverage and stats included). */
export async function fetchSeriesResult(
  ep: Endpoint,
  key: string,
  fromMs: number,
  toMs: number,
  maxPoints = 600,
): Promise<SeriesResult | null> {
  const r = await req<SeriesResult>(
    ep,
    `/series?key=${encodeURIComponent(key)}&from=${fromMs}&to=${toMs}&maxPoints=${maxPoints}`,
  );
  return r.ok ? r.data : null;
}

/** Fetch history for one series (charts). */
export async function fetchSeries(
  ep: Endpoint,
  key: string,
  fromMs: number,
  toMs: number,
): Promise<{ t: number; v: number }[]> {
  const result = await fetchSeriesResult(ep, key, fromMs, toMs);
  return result?.samples ?? [];
}

// ------------------------------------------------------------------- actions

/** An action exactly as the Pi describes it — including whether it can run. */
export interface RemoteAction {
  id: string;
  category: string;
  name: string;
  command: string;
  expectedDurationS: number;
  destructive: boolean;
  dropsTunnel: boolean;
  privileged?: boolean;
  confirmText?: string;
  lastRun?: { at: number; exitCode: number; durationS: number };
  available?: boolean;
  unavailableReason?: string;
}

export interface ActionOutcome {
  actionId: string;
  exitCode: number;
  durationS: number;
  stdoutTail: string;
  stderrTail: string;
  via: string;
  /** Set when the action never ran (no helper, timeout, unreachable Pi). */
  error?: string;
}

export async function fetchActions(ep: Endpoint): Promise<RemoteAction[] | null> {
  const r = await req<RemoteAction[]>(ep, '/actions');
  return r.ok ? r.data : null;
}

/** Ask the Pi to run an allow-listed action. Only an id crosses the wire. */
export async function runRemoteAction(ep: Endpoint, id: string): Promise<ActionOutcome> {
  const r = await req<ActionOutcome>(ep, `/actions/${encodeURIComponent(id)}/run`, { method: 'POST' });
  if (r.ok) return r.data;
  return {
    actionId: id,
    exitCode: -1,
    durationS: 0,
    stdoutTail: '',
    stderrTail: '',
    via: 'unknown',
    error: r.error,
  };
}

// --------------------------------------------------------------- rules/alerts

export interface RemoteRule {
  id: string;
  seriesKey: string;
  op: 'above' | 'below';
  threshold: number;
  dwellS: number;
  severity: 'info' | 'warning' | 'critical';
  enabled: boolean;
  notify: boolean;
}

export interface RemoteAlert {
  id: string;
  ruleId: string;
  agentId: string;
  seriesKey: string;
  severity: 'info' | 'warning' | 'critical';
  title: string;
  firedAt: number;
  resolvedAt: number | null;
  acknowledgedAt: number | null;
  snoozedUntil: number | null;
  peak: { v: number; t: number };
}

export async function fetchRules(ep: Endpoint): Promise<RemoteRule[] | null> {
  const r = await req<RemoteRule[]>(ep, '/rules');
  return r.ok ? r.data : null;
}

export async function putRule(ep: Endpoint, rule: RemoteRule): Promise<string | null> {
  const r = await req(ep, `/rules/${encodeURIComponent(rule.id)}`, { method: 'PUT', body: rule });
  return r.ok ? null : r.error;
}

export async function deleteRemoteRule(ep: Endpoint, id: string): Promise<string | null> {
  const r = await req(ep, `/rules/${encodeURIComponent(id)}`, { method: 'DELETE' });
  return r.ok ? null : r.error;
}

export async function fetchAlerts(ep: Endpoint, limit = 200): Promise<RemoteAlert[] | null> {
  const r = await req<RemoteAlert[]>(ep, `/alerts?limit=${limit}`);
  return r.ok ? r.data : null;
}

export async function ackRemoteAlert(ep: Endpoint, id: string): Promise<string | null> {
  const r = await req(ep, `/alerts/${encodeURIComponent(id)}/ack`, { method: 'POST' });
  return r.ok ? null : r.error;
}

export async function snoozeRemoteAlert(
  ep: Endpoint,
  id: string,
  untilMs: number,
): Promise<string | null> {
  const r = await req(ep, `/alerts/${encodeURIComponent(id)}/snooze`, {
    method: 'POST',
    body: { untilMs },
  });
  return r.ok ? null : r.error;
}

/** Backtest a candidate rule against the Pi's own history. */
export async function remoteBacktest(
  ep: Endpoint,
  rule: { seriesKey: string; op: 'above' | 'below'; threshold: number; dwellS: number },
  fromMs: number,
  toMs: number,
): Promise<{ spans: { from: number; to: number }[]; coverage: { from: number; to: number }[] } | null> {
  const r = await req<{ spans: { from: number; to: number }[]; coverage: { from: number; to: number }[] }>(
    ep,
    '/backtest',
    { method: 'POST', body: { ...rule, from: fromMs, to: toMs } },
  );
  return r.ok ? r.data : null;
}

/** The Agent's own account of itself, for the Diagnostics screen. */
export interface AgentDiagnostics {
  name: string;
  version: string;
  uptimeS: number;
  configSource: string | null;
  dbPath: string;
  samplingIntervalS: number;
  store: {
    series: number;
    samplesRaw: number;
    samplesRollup: number;
    coverageIntervals: number;
    alerts: number;
    oldestSampleT: number | null;
  };
  pendingSamples: number;
  privilegedHelper: boolean;
  actions: number;
  runningActionId: string | null;
  shellSessions: { live: number; awaitingReattach: number };
  shellGraceS: number;
}

export async function fetchDiagnostics(ep: Endpoint): Promise<AgentDiagnostics | null> {
  const r = await req<AgentDiagnostics>(ep, '/diagnostics');
  return r.ok ? r.data : null;
}

/** Reachability probe used while waiting for a Pi to come back after a reboot. */
export async function pingAgent(ep: Endpoint): Promise<boolean> {
  const r = await req(ep, '/health');
  return r.ok;
}
