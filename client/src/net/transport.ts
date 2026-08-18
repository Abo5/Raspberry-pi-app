// One place that decides real vs simulated transport for an Agent.
// A paired Pi with a saved endpoint uses the real Agent API; the demo Pi and
// anything without an endpoint uses the in-app simulation.
//
// Screens call the functions here, never the simulation directly, so "is this
// Pi real?" is answered in exactly one file. Every real path reports its own
// failures into the event log — an action that didn't run must never look like
// one that did.
import { useStore } from '../store/useStore';
import { runAction as runSimAction, startTunnel, stopTunnel, goOffline } from '../sim/tunnel';
import { backtestSpans } from '../sim/backtest';
import { sampleSeries } from '../sim/metrics';
import { AgentAction, Alert, AlertRule, SeriesKey } from '../types';
import {
  ackRemoteAlert,
  connectLocal,
  deleteRemoteRule,
  disconnectLocal,
  Endpoint,
  fetchActions,
  fetchAlerts,
  fetchRules,
  pingAgent,
  putRule,
  remoteBacktest,
  RemoteAction,
  RemoteAlert,
  runRemoteAction,
  snoozeRemoteAlert,
} from './localTransport';

const S = () => useStore.getState();

export function isReal(agentId: string | null | undefined): boolean {
  if (!agentId) return false;
  return !!useStore.getState().endpoints[agentId];
}

/** The current Pi's endpoint, or undefined when it's the demo. */
function endpoint(): Endpoint | undefined {
  const id = S().currentAgentId;
  return id ? S().endpoints[id] : undefined;
}

export function connectAgent(agentId: string | null): void {
  const ep = agentId ? useStore.getState().endpoints[agentId] : undefined;
  if (ep) {
    // Load the Pi's own actions, rules and alert history once the link is up.
    connectLocal(ep).then(() => {
      if (S().connection.kind === 'connected') void syncFromAgent();
    });
  } else {
    startTunnel();
  }
}

export function disconnectAgent(): void {
  disconnectLocal();
  stopTunnel();
}

// ---------------------------------------------------------------- state sync

function toAction(a: RemoteAction): AgentAction {
  return {
    id: a.id,
    category: a.category,
    name: a.name,
    command: a.command,
    expectedDurationS: a.expectedDurationS,
    destructive: a.destructive,
    dropsTunnel: a.dropsTunnel,
    privileged: a.privileged,
    confirmText: a.confirmText,
    lastRun: a.lastRun,
    available: a.available,
    unavailableReason: a.unavailableReason,
  };
}

function toAlert(a: RemoteAlert, agentId: string): Alert {
  return {
    id: a.id,
    ruleId: a.ruleId,
    // The Pi doesn't know this phone's local id for it, so stamp it here.
    agentId,
    seriesKey: a.seriesKey as SeriesKey,
    severity: a.severity,
    title: a.title,
    firedAt: a.firedAt,
    resolvedAt: a.resolvedAt,
    acknowledgedAt: a.acknowledgedAt,
    snoozedUntil: a.snoozedUntil,
    peak: a.peak,
  };
}

/**
 * Replace the local actions/rules/alerts with the Pi's. The Pi is authoritative
 * for all three (data-model §7), so this overwrites rather than merges.
 */
export async function syncFromAgent(): Promise<void> {
  const ep = endpoint();
  const agentId = S().currentAgentId;
  if (!ep || !agentId) return;

  const [actions, rules, alerts] = await Promise.all([
    fetchActions(ep),
    fetchRules(ep),
    fetchAlerts(ep),
  ]);

  const patch: { actions?: AgentAction[]; rules?: AlertRule[]; alerts?: Alert[] } = {};
  if (actions) patch.actions = actions.map(toAction);
  if (rules) patch.rules = rules as AlertRule[];
  if (alerts) patch.alerts = alerts.map((a) => toAlert(a, agentId));
  if (Object.keys(patch).length) S().set(patch);

  // Say which parts failed instead of showing stale data as current.
  const missing = [
    !actions && 'actions',
    !rules && 'rules',
    !alerts && 'alert history',
  ].filter(Boolean);
  if (missing.length) S().addEvent('WARN', `could not load ${missing.join(', ')} from the Pi`);
  else S().addEvent('INFO', `loaded ${patch.actions?.length ?? 0} actions, ${patch.rules?.length ?? 0} rules from the Pi`);
}

/** Re-read only the alert history (after an ack/snooze, or on pull-to-refresh). */
export async function refreshAlerts(): Promise<void> {
  const ep = endpoint();
  const agentId = S().currentAgentId;
  if (!ep || !agentId) return;
  const alerts = await fetchAlerts(ep);
  if (alerts) S().set({ alerts: alerts.map((a) => toAlert(a, agentId)) });
}

// ------------------------------------------------------------------- actions

/**
 * Run an allow-listed action. Real Pi → POST the id and report the true exit
 * code; demo → the simulation. Tunnel-dropping actions drive the reboot watch
 * from real events (socket closed → Pi answers again), never from a timer.
 */
export async function runAgentAction(actionId: string): Promise<void> {
  const ep = endpoint();
  const action = S().actions.find((a) => a.id === actionId);
  if (!action) return;

  if (!ep) {
    runSimAction(actionId);
    return;
  }

  if (action.available === false) {
    S().addEvent('ERROR', `${action.name} is unavailable: ${action.unavailableReason ?? 'the Pi refused it'}`);
    return;
  }

  S().set({ runningActionId: actionId });
  S().addEvent('INFO', `action started: ${action.name}`);

  if (action.dropsTunnel) {
    S().set({
      rebootWatch: {
        actionId,
        actionName: action.name,
        phase: 'sent',
        startedAt: Date.now(),
        offlineAt: null,
        expectedS: action.expectedDurationS,
      },
    });
  }

  const outcome = await runRemoteAction(ep, actionId);

  if (action.dropsTunnel) {
    // The request itself may not return cleanly — the Pi is going down. Either
    // way, from here the watch is driven by whether the Pi answers.
    const w = S().rebootWatch;
    if (w && w.actionId === actionId) S().set({ rebootWatch: { ...w, phase: 'acked' } });
    S().set({ runningActionId: null });
    void watchForReturn(ep, actionId, action.expectedDurationS);
    return;
  }

  S().set({ runningActionId: null });
  if (outcome.error) {
    S().addEvent('ERROR', `${action.name} did not run: ${outcome.error}`);
  } else {
    S().addEvent(
      outcome.exitCode === 0 ? 'INFO' : 'WARN',
      `action finished: ${action.name} · exit ${outcome.exitCode}${
        outcome.exitCode !== 0 && outcome.stderrTail ? ` · ${outcome.stderrTail.split('\n').slice(-1)[0]}` : ''
      }`,
    );
  }
  // The Pi records the run, so re-read rather than guessing what it stored.
  const actions = await fetchActions(ep);
  if (actions) S().set({ actions: actions.map(toAction) });
}

/**
 * Poll the Pi until it stops answering (it really did go down) and then until it
 * answers again. Both transitions are observed, not assumed.
 */
async function watchForReturn(ep: Endpoint, actionId: string, expectedS: number): Promise<void> {
  const stillWatching = () => S().rebootWatch?.actionId === actionId;
  const deadline = Date.now() + Math.max(120, expectedS * 4) * 1000;

  // 1) wait for it to actually go away
  while (stillWatching() && Date.now() < deadline) {
    if (!(await pingAgent(ep))) {
      const w = S().rebootWatch;
      if (w && w.actionId === actionId && w.phase !== 'offline') {
        S().set({ rebootWatch: { ...w, phase: 'offline', offlineAt: Date.now() } });
        goOffline();
      }
      break;
    }
    await sleep(1500);
  }

  // 2) wait for it to come back
  while (stillWatching() && Date.now() < deadline) {
    if (await pingAgent(ep)) {
      const w = S().rebootWatch;
      if (w && w.actionId === actionId) S().set({ rebootWatch: { ...w, phase: 'back' } });
      S().addEvent('INFO', 'agent reachable again');
      connectAgent(S().currentAgentId);
      return;
    }
    await sleep(2000);
  }

  if (stillWatching()) {
    // A shutdown never comes back, and neither does a Pi that failed to boot.
    // Leave the watch showing "offline" and say so plainly.
    S().addEvent('WARN', 'the Pi has not come back yet');
  }
}

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

// --------------------------------------------------------------------- rules

/** Save a rule. On a real Pi the Pi owns it, so a rejection is surfaced. */
export async function saveRule(rule: AlertRule): Promise<string | null> {
  const ep = endpoint();
  if (!ep) {
    S().upsertRule(rule);
    return null;
  }
  const error = await putRule(ep, rule as any);
  if (error) {
    S().addEvent('ERROR', `the Pi refused the rule: ${error}`);
    return error;
  }
  S().upsertRule(rule); // reflect it locally only once the Pi accepted it
  return null;
}

export async function removeRule(id: string): Promise<string | null> {
  const ep = endpoint();
  if (!ep) {
    S().deleteRule(id);
    return null;
  }
  const error = await deleteRemoteRule(ep, id);
  if (error) {
    S().addEvent('ERROR', `the Pi refused to delete the rule: ${error}`);
    return error;
  }
  S().deleteRule(id);
  return null;
}

// -------------------------------------------------------------------- alerts

export async function acknowledgeAlert(id: string): Promise<void> {
  const ep = endpoint();
  S().ackAlert(id); // immediate feedback
  if (!ep) return;
  const error = await ackRemoteAlert(ep, id);
  if (error) {
    S().addEvent('WARN', `the Pi did not record the acknowledgement: ${error}`);
    void refreshAlerts(); // fall back to the Pi's truth
  }
}

export async function snoozeAlertUntil(id: string, untilMs: number): Promise<void> {
  const ep = endpoint();
  S().snoozeAlert(id, untilMs);
  if (!ep) return;
  const error = await snoozeRemoteAlert(ep, id, untilMs);
  if (error) {
    S().addEvent('WARN', `the Pi did not record the snooze: ${error}`);
    void refreshAlerts();
  }
}

// ------------------------------------------------------------------ backtest

export interface BacktestResult {
  spans: { from: number; to: number }[];
  /** Spans the Pi had history for. Empty on the demo, where history is generated. */
  coverage: { from: number; to: number }[];
  /** True when the Pi computed this against its own stored samples. */
  fromRealHistory: boolean;
}

/**
 * "Would have fired N times" for the rule editor. A real Pi answers from its own
 * stored history; the demo runs the same pure function over simulated samples.
 */
export async function backtestRule(
  rule: { seriesKey: SeriesKey; op: 'above' | 'below'; threshold: number; dwellS: number },
  rangeMs: number,
): Promise<BacktestResult> {
  const to = Date.now();
  const from = to - rangeMs;
  const ep = endpoint();
  if (ep) {
    const result = await remoteBacktest(ep, rule, from, to);
    if (result) {
      return { spans: result.spans, coverage: result.coverage, fromRealHistory: true };
    }
    // Say nothing rather than showing the demo's answer for a real Pi.
    return { spans: [], coverage: [], fromRealHistory: false };
  }
  const samples = sampleSeries(rule.seriesKey, from, to, 240);
  return {
    spans: backtestSpans(samples, rule, to),
    coverage: [{ from, to }],
    fromRealHistory: false,
  };
}
