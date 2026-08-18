// The real/simulated dispatcher (src/net/transport.ts). These tests exist to pin
// the honesty rules: what the Pi says is what the app shows, a refusal is
// surfaced rather than swallowed, and a demo answer never stands in for a real
// Pi's.
import { useStore } from '../store/useStore';
import {
  acknowledgeAlert,
  backtestRule,
  isReal,
  runAgentAction,
  saveRule,
  syncFromAgent,
} from '../net/transport';
import { AgentAction, AlertRule } from '../types';

const EP = { ip: '10.0.0.5', port: '8443', token: 'TOK' };

// `globalThis` rather than Node's `global`, so this file needs no @types/node.
declare const globalThis: { fetch: unknown };

/** A minimal fetch double: route → [status, body]. */
type Route = (url: string, init?: any) => [number, unknown] | undefined;
let routes: Route[] = [];
const calls: { url: string; method: string; body?: any }[] = [];

function mockFetch() {
  (globalThis as any).fetch = jest.fn(async (url: string, init?: any) => {
    calls.push({
      url,
      method: init?.method ?? 'GET',
      body: init?.body ? JSON.parse(init.body) : undefined,
    });
    for (const r of routes) {
      const hit = r(url, init);
      if (hit) {
        const [status, body] = hit;
        return {
          ok: status >= 200 && status < 300,
          status,
          text: async () => (body === undefined ? '' : JSON.stringify(body)),
          json: async () => body,
        };
      }
    }
    throw new Error('network down');
  });
}

/** Put the store in "connected to a real Pi" state. */
function connectedToRealPi() {
  useStore.getState().set({
    currentAgentId: 'pi-1',
    endpoints: { 'pi-1': EP },
    connection: { kind: 'connected', path: 'direct', rttMs: 12, verified: true },
    actions: [],
    rules: [],
    alerts: [],
    events: [],
    runningActionId: null,
    rebootWatch: null,
  });
}

beforeEach(() => {
  routes = [];
  calls.length = 0;
  mockFetch();
  connectedToRealPi();
});

describe('isReal', () => {
  it('is true only for a Pi with a saved endpoint', () => {
    expect(isReal('pi-1')).toBe(true);
    expect(isReal('demo')).toBe(false);
    expect(isReal(null)).toBe(false);
  });
});

describe('syncFromAgent', () => {
  const remoteAction = {
    id: 'reboot',
    category: 'Power',
    name: 'Reboot the Pi',
    command: 'systemctl reboot',
    expectedDurationS: 45,
    destructive: true,
    dropsTunnel: true,
    privileged: true,
    confirmText: 'Everything stops.',
    available: false,
    unavailableReason: 'needs the privileged helper, which is not installed',
  };

  it('takes the Pi as the source of truth for actions, rules and alerts', async () => {
    routes = [
      (u) => (u.includes('/actions') ? [200, [remoteAction]] : undefined),
      (u) =>
        u.includes('/rules')
          ? [
              200,
              [
                {
                  id: 'temp-warning',
                  seriesKey: 'cpu.temp_c',
                  op: 'above',
                  threshold: 75,
                  dwellS: 120,
                  severity: 'warning',
                  enabled: true,
                  notify: true,
                },
              ],
            ]
          : undefined,
      (u) =>
        u.includes('/alerts')
          ? [
              200,
              [
                {
                  id: 'al-1',
                  ruleId: 'temp-warning',
                  agentId: 'panda', // the Pi's own name for itself
                  seriesKey: 'cpu.temp_c',
                  severity: 'warning',
                  title: 'SoC temperature above 75.0 °C',
                  firedAt: 1000,
                  resolvedAt: null,
                  acknowledgedAt: null,
                  snoozedUntil: null,
                  peak: { v: 81, t: 1200 },
                },
              ],
            ]
          : undefined,
    ];

    await syncFromAgent();
    const s = useStore.getState();
    expect(s.actions).toHaveLength(1);
    expect(s.actions[0].available).toBe(false);
    expect(s.actions[0].unavailableReason).toContain('helper');
    expect(s.rules[0].id).toBe('temp-warning');
    // The alert is re-stamped with this phone's id for the Pi, not the Pi's name.
    expect(s.alerts[0].agentId).toBe('pi-1');
    expect(s.alerts[0].peak.v).toBe(81);
  });

  it('says which parts it could not load rather than showing stale data as current', async () => {
    useStore.getState().set({ actions: [{ id: 'stale' } as AgentAction] });
    routes = [
      (u) => (u.includes('/rules') ? [200, []] : undefined),
      (u) => (u.includes('/alerts') ? [200, []] : undefined),
      (u) => (u.includes('/actions') ? [500, 'store error'] : undefined),
    ];
    await syncFromAgent();
    const s = useStore.getState();
    expect(s.actions).toEqual([{ id: 'stale' }]); // untouched, not silently emptied
    expect(s.events.some((e) => e.level === 'WARN' && e.message.includes('actions'))).toBe(true);
  });
});

describe('runAgentAction', () => {
  const plain: AgentAction = {
    id: 'clear-cache',
    category: 'Maintenance',
    name: 'Clear the cache',
    command: 'apt-get clean',
    expectedDurationS: 4,
    destructive: false,
    dropsTunnel: false,
    available: true,
  };

  it('sends only the id and reports the real exit code', async () => {
    useStore.getState().set({ actions: [plain] });
    routes = [
      (u, i) =>
        u.includes('/actions/clear-cache/run') && i?.method === 'POST'
          ? [200, { actionId: 'clear-cache', exitCode: 0, durationS: 1.2, stdoutTail: 'done', stderrTail: '', via: 'agent' }]
          : undefined,
      (u) => (u.endsWith('/actions') ? [200, [{ ...plain, lastRun: { at: 5, exitCode: 0, durationS: 1.2 } }]] : undefined),
    ];

    await runAgentAction('clear-cache');
    const post = calls.find((c) => c.method === 'POST')!;
    expect(post.url).toContain('/actions/clear-cache/run');
    expect(post.body).toBeUndefined(); // no command crosses the wire
    const s = useStore.getState();
    expect(s.runningActionId).toBeNull();
    expect(s.events.some((e) => e.message.includes('exit 0'))).toBe(true);
    // The Pi's record of the run is re-read, not guessed at.
    expect(s.actions[0].lastRun?.exitCode).toBe(0);
  });

  it('reports a non-zero exit as a warning with the Pi stderr', async () => {
    useStore.getState().set({ actions: [plain] });
    routes = [
      (u) =>
        u.includes('/run')
          ? [200, { actionId: 'clear-cache', exitCode: 100, durationS: 0.4, stdoutTail: '', stderrTail: 'E: dpkg locked', via: 'agent' }]
          : undefined,
      (u) => (u.endsWith('/actions') ? [200, [plain]] : undefined),
    ];
    await runAgentAction('clear-cache');
    const s = useStore.getState();
    const ev = s.events.find((e) => e.message.includes('exit 100'));
    expect(ev?.level).toBe('WARN');
    expect(ev?.message).toContain('dpkg locked');
  });

  it('reports an action that never ran as an error, not a success', async () => {
    useStore.getState().set({ actions: [{ ...plain, id: 'apt-upgrade', privileged: true }] });
    routes = [
      (u) =>
        u.includes('/run')
          ? [
              503,
              {
                actionId: 'apt-upgrade',
                exitCode: -1,
                durationS: 0,
                stdoutTail: '',
                stderrTail: '',
                via: 'helper',
                error: 'this action needs the privileged helper, which is not installed',
              },
            ]
          : undefined,
      (u) => (u.endsWith('/actions') ? [200, []] : undefined),
    ];
    await runAgentAction('apt-upgrade');
    const s = useStore.getState();
    const ev = s.events.find((e) => e.level === 'ERROR');
    expect(ev?.message).toContain('did not run');
    expect(ev?.message).toContain('not installed');
    expect(s.runningActionId).toBeNull();
  });

  it('refuses to send an action the Pi has already declared unavailable', async () => {
    useStore.getState().set({ actions: [{ ...plain, available: false, unavailableReason: 'no helper' }] });
    await runAgentAction('clear-cache');
    expect(calls.some((c) => c.method === 'POST')).toBe(false);
    expect(useStore.getState().events.some((e) => e.level === 'ERROR' && e.message.includes('no helper'))).toBe(true);
  });
});

describe('saveRule', () => {
  const rule: AlertRule = {
    id: 'r-new',
    seriesKey: 'cpu.temp_c',
    op: 'above',
    threshold: 80,
    dwellS: 60,
    severity: 'warning',
    enabled: true,
    notify: true,
  };

  it('stores the rule locally only after the Pi accepts it', async () => {
    routes = [(u, i) => (u.includes('/rules/r-new') && i?.method === 'PUT' ? [200, rule] : undefined)];
    expect(await saveRule(rule)).toBeNull();
    expect(useStore.getState().rules.map((r) => r.id)).toContain('r-new');
  });

  it('surfaces the Pi refusal and leaves local state alone', async () => {
    routes = [(u, i) => (u.includes('/rules/') && i?.method === 'PUT' ? [400, 'op must be `above` or `below`'] : undefined)];
    const error = await saveRule({ ...rule, op: 'sideways' as any });
    expect(error).toContain('above');
    expect(useStore.getState().rules).toHaveLength(0);
    expect(useStore.getState().events.some((e) => e.level === 'ERROR')).toBe(true);
  });
});

describe('acknowledgeAlert', () => {
  it('acknowledges locally at once and warns if the Pi did not record it', async () => {
    useStore.getState().set({
      alerts: [
        {
          id: 'al-1',
          ruleId: 'r1',
          agentId: 'pi-1',
          seriesKey: 'cpu.temp_c',
          severity: 'warning',
          title: 't',
          firedAt: 1,
          resolvedAt: null,
          acknowledgedAt: null,
          snoozedUntil: null,
          peak: { v: 1, t: 1 },
        },
      ],
    });
    routes = [
      (u) => (u.includes('/ack') ? [404, 'no such alert'] : undefined),
      (u) => (u.includes('/alerts?') ? [200, []] : undefined),
    ];
    await acknowledgeAlert('al-1');
    expect(useStore.getState().events.some((e) => e.level === 'WARN')).toBe(true);
  });
});

describe('backtestRule', () => {
  const candidate = { seriesKey: 'cpu.temp_c' as const, op: 'above' as const, threshold: 80, dwellS: 60 };

  it('uses the Pi history and reports how much there was', async () => {
    routes = [
      (u, i) =>
        u.includes('/backtest') && i?.method === 'POST'
          ? [200, { spans: [{ from: 10, to: 200 }], coverage: [{ from: 0, to: 3600000 }], count: 1 }]
          : undefined,
    ];
    const r = await backtestRule(candidate, 24 * 3_600_000);
    expect(r.fromRealHistory).toBe(true);
    expect(r.spans).toHaveLength(1);
    expect(r.coverage[0].to).toBe(3600000);
  });

  it('returns nothing rather than a simulated answer when the Pi is unreachable', async () => {
    routes = []; // every call throws
    const r = await backtestRule(candidate, 24 * 3_600_000);
    expect(r.fromRealHistory).toBe(false);
    expect(r.spans).toEqual([]);
    expect(r.coverage).toEqual([]);
  });

  it('falls back to the simulation only for the demo Pi', async () => {
    useStore.getState().set({ currentAgentId: 'demo', endpoints: {} });
    const r = await backtestRule({ ...candidate, threshold: 0 }, 24 * 3_600_000);
    // threshold 0 always holds, so the demo's generated history fires once.
    expect(r.spans.length).toBeGreaterThan(0);
    expect(r.fromRealHistory).toBe(false);
    expect(calls).toHaveLength(0); // nothing was asked of any Pi
  });
});
