// Diagnostics — the connection inspector (§16). Field names match the Glossary
// exactly so a value copied from here can be pasted into an issue.
import React, { useEffect, useState } from 'react';
import { Text, View } from 'react-native';
import { useTheme } from '../../theme';
import { useStore } from '../../store/useStore';
import { Screen, Card, Eyebrow } from '../../components/Shared';
import { Sparkline } from '../../components/Sparkline';
import { EmptyState } from '../../components/States';
import { ActionButton } from '../../components/ActionButton';
import { hexGroups } from '../../lib/fingerprint';
import { fmtClock, fmtDuration, fmtRelative } from '../../lib/format';
import { goOffline, startTunnel } from '../../sim/tunnel';
import { AgentDiagnostics, fetchDiagnostics, pingAgent } from '../../net/localTransport';

function FactRow({ k, v }: { k: string; v: string }) {
  const { c, type } = useTheme();
  return (
    <View style={{ flexDirection: 'row', paddingVertical: 3 }}>
      <Text style={[type.micro, { color: c.text.tertiary, width: 110, paddingTop: 3 }]}>{k.toUpperCase()}</Text>
      <Text style={[type.monoBody, { color: c.text.primary, flex: 1 }]}>{v}</Text>
    </View>
  );
}

export function Diagnostics() {
  const { c, type } = useTheme();
  const agent = useStore((s) => s.agents.find((a) => a.id === s.currentAgentId));
  const connection = useStore((s) => s.connection);
  const rtt = useStore((s) => s.rttHistory);
  const events = useStore((s) => s.events);
  const shellOpen = useStore((s) => s.shellSessionStartedAt != null);
  const agentId = useStore((s) => s.currentAgentId);
  const endpoint = useStore((s) => (agentId ? s.endpoints[agentId] : undefined));
  const real = !!endpoint;

  // A real Pi is asked what it actually is. Nothing on this screen is invented
  // for a real Pi: if we cannot get a fact, it shows as "—".
  const [remote, setRemote] = useState<AgentDiagnostics | null>(null);
  const [remoteError, setRemoteError] = useState(false);
  useEffect(() => {
    let alive = true;
    if (!endpoint) {
      setRemote(null);
      return undefined;
    }
    const load = () =>
      fetchDiagnostics(endpoint).then((d) => {
        if (!alive) return;
        setRemote(d);
        setRemoteError(d == null);
      });
    load();
    const timer = setInterval(load, 5000);
    return () => {
      alive = false;
      clearInterval(timer);
    };
  }, [endpoint?.ip, endpoint?.port]);

  if (connection.kind === 'unknown') {
    return (
      <Screen>
        <EmptyState
          icon="pulse-outline"
          title="Never connected"
          body={`This phone hasn't reached ${agent?.name ?? 'the Pi'} yet, so there's nothing to inspect.`}
        />
      </Screen>
    );
  }

  const connected = connection.kind === 'connected';
  const rttNow = connected ? connection.rttMs : null;
  const vs = rtt.map((r) => r.v).sort((a, b) => a - b);
  const p = (f: number) => (vs.length ? Math.round(vs[Math.min(vs.length - 1, Math.floor(vs.length * f))]) : 0);

  // Byte counters are only shown for the demo, where they are generated. The LAN
  // transport doesn't meter per-channel traffic, so for a real Pi the column is
  // blank rather than filled with a plausible number.
  const liveShells = remote?.shellSessions.live ?? 0;
  const channels: [string, boolean, string][] = real
    ? [
        ['telemetry', connected, ''],
        ['shell', liveShells > 0, liveShells > 0 ? `${liveShells} session${liveShells === 1 ? '' : 's'}` : ''],
        ['screen', false, 'not implemented (Phase 5)'],
        ['input', false, 'not implemented (Phase 5)'],
        ['files', false, 'not implemented'],
      ]
    : [
        ['control', connected, '↑ 4.1 KB ↓ 12 KB'],
        ['telemetry', connected, '↑ 0.2 KB ↓ 880 KB'],
        ['shell', connected && shellOpen, shellOpen ? '↑ 3.4 KB ↓ 41 KB' : ''],
        ['screen', false, ''],
        ['input', false, ''],
        ['files', false, ''],
      ];

  return (
    <Screen>
      {!real && (
        <Text style={[type.footnote, { color: c.status.info, marginBottom: 10 }]}>
          This is the built-in demo Pi. The figures below are generated, not measured.
        </Text>
      )}

      <Eyebrow>TUNNEL</Eyebrow>
      <Card style={{ padding: 14 }}>
        <FactRow k="State" v={connected ? 'established' : connection.kind} />
        <FactRow k="Path" v={real ? (connected ? 'direct (same network)' : '—') : connected ? `${connection.path} (server-reflexive)` : '—'} />
        <FactRow
          k="Transport"
          v={real ? 'WebSocket over plain HTTP on the LAN' : 'WebSocket (simulated)'}
        />
        {/* The OS doesn't hand a JS app its own socket address, so this is not
            shown for a real Pi rather than guessed at. */}
        <FactRow k="Local" v={real ? '—' : '192.168.1.44:54210'} />
        <FactRow k="Remote" v={real ? `${endpoint!.ip}:${endpoint!.port}` : '81.x.x.x:41822'} />
      </Card>

      {real && (
        <>
          <Eyebrow>AGENT</Eyebrow>
          <Card style={{ padding: 14 }}>
            {remoteError && (
              <Text style={[type.footnote, { color: c.status.warning, marginBottom: 6 }]}>
                Could not read the Agent's diagnostics just now.
              </Text>
            )}
            <FactRow k="Version" v={remote?.version ?? '—'} />
            <FactRow k="Name" v={remote?.name ?? '—'} />
            <FactRow k="Uptime" v={remote ? fmtDuration(remote.uptimeS) : '—'} />
            <FactRow k="Sampling" v={remote ? `every ${remote.samplingIntervalS} s` : '—'} />
            <FactRow k="Config" v={remote?.configSource ?? (remote ? 'built-in defaults' : '—')} />
            <FactRow k="Actions" v={remote ? `${remote.actions} allow-listed` : '—'} />
            <FactRow
              k="Root helper"
              v={remote ? (remote.privilegedHelper ? 'installed' : 'not installed') : '—'}
            />
            <FactRow k="Running" v={remote?.runningActionId ?? 'nothing'} />
            <FactRow
              k="Shells"
              v={
                remote
                  ? `${remote.shellSessions.live} live, ${remote.shellSessions.awaitingReattach} awaiting reattach (grace ${fmtDuration(remote.shellGraceS)})`
                  : '—'
              }
            />
          </Card>

          <Eyebrow>HISTORY ON THE PI</Eyebrow>
          <Card style={{ padding: 14 }}>
            <FactRow k="Database" v={remote?.dbPath ?? '—'} />
            <FactRow k="Series" v={remote ? String(remote.store.series) : '—'} />
            <FactRow
              k="Samples"
              v={
                remote
                  ? `${remote.store.samplesRaw.toLocaleString()} raw · ${remote.store.samplesRollup.toLocaleString()} rolled up`
                  : '—'
              }
            />
            <FactRow
              k="Oldest"
              v={remote?.store.oldestSampleT ? fmtRelative(remote.store.oldestSampleT) + ' ago' : '—'}
            />
            <FactRow
              k="Coverage"
              v={remote ? `${remote.store.coverageIntervals} interval(s)` : '—'}
            />
            <FactRow k="Unwritten" v={remote ? `${remote.pendingSamples} sample(s) buffered` : '—'} />
            <FactRow k="Alerts" v={remote ? String(remote.store.alerts) : '—'} />
          </Card>
        </>
      )}

      <Eyebrow>LATENCY</Eyebrow>
      <Card style={{ padding: 14 }}>
        <Sparkline samples={rtt.map((r) => ({ t: r.t, v: r.v }))} width={300} height={36} />
        <Text style={[type.metricS, { color: c.text.secondary, marginTop: 8 }]}>
          now {rttNow ?? '—'} ms · p50 {p(0.5)} · p95 {p(0.95)} · max {vs.length ? vs[vs.length - 1] : '—'}
        </Text>
      </Card>

      <Eyebrow>CHANNELS</Eyebrow>
      <Card style={{ padding: 14 }}>
        {channels.map(([name, open, traffic]) => (
          <View key={name} style={{ flexDirection: 'row', paddingVertical: 3 }}>
            <Text style={[type.monoBody, { color: c.text.primary, width: 100 }]}>{name}</Text>
            <Text style={[type.monoBody, { color: open ? c.status.ok : c.text.tertiary, width: 70 }]}>
              {open ? 'open' : 'closed'}
            </Text>
            <Text style={[type.monoBody, { color: c.text.secondary, flex: 1 }]}>{traffic}</Text>
          </View>
        ))}
      </Card>

      <Eyebrow>SECURITY</Eyebrow>
      <Card style={{ padding: 14 }}>
        {real ? (
          <>
            {/* The LAN link is a bearer token over plain HTTP. Saying "Noise_IK"
                here would be the worst kind of lie: reassuring and false. */}
            <FactRow k="Handshake" v="none — bearer token" />
            <FactRow k="Encryption" v="none (plain HTTP on your network)" />
            <FactRow k="Forward sec." v="no" />
            <Text style={[type.footnote, { color: c.status.warning, marginTop: 8 }]}>
              This connection is only as private as your local network. End-to-end
              encryption and key verification arrive with the Rendezvous transport;
              until then, do not use this over a network you don't trust.
            </Text>
          </>
        ) : (
          <>
            <FactRow k="Handshake" v="Noise_IK (simulated)" />
            <FactRow k="Peer key" v={agent ? hexGroups(agent.fingerprintHex).slice(0, 4).join(' ') + ' …' : '—'} />
            <FactRow k="Verified" v={agent?.verifiedAt ? new Date(agent.verifiedAt).toDateString() : 'no'} />
            <FactRow k="Forward sec." v="yes (ephemeral)" />
          </>
        )}
      </Card>

      <Eyebrow>RECENT EVENTS</Eyebrow>
      <Card style={{ padding: 14 }}>
        {events.slice(0, 12).map((e, i) => (
          <View key={i} style={{ flexDirection: 'row', paddingVertical: 2 }}>
            <Text style={[type.monoBody, { color: c.text.tertiary, width: 60, fontSize: 12 }]}>{fmtClock(e.t)}</Text>
            <Text
              style={[
                type.monoBody,
                {
                  color: e.level === 'WARN' ? c.status.warning : e.level === 'ERROR' ? c.status.critical : c.text.secondary,
                  width: 50,
                  fontSize: 12,
                },
              ]}
            >
              {e.level}
            </Text>
            <Text style={[type.monoBody, { color: c.text.primary, flex: 1, fontSize: 12 }]}>{e.message}</Text>
          </View>
        ))}
        {events.length === 0 && <Text style={[type.footnote, { color: c.text.tertiary }]}>No events yet.</Text>}
      </Card>

      <ActionButton
        label="Run a connection test"
        variant="secondary"
        onPress={() => {
          const add = useStore.getState().addEvent;
          if (endpoint) {
            // A real test: time real requests and report what actually happened.
            void (async () => {
              const t0 = Date.now();
              const reachable = await pingAgent(endpoint);
              add(
                reachable ? 'INFO' : 'ERROR',
                `test: reach ${endpoint.ip}:${endpoint.port} · ${reachable ? 'pass' : 'fail'} · ${Date.now() - t0}ms`,
              );
              if (!reachable) return;
              const t1 = Date.now();
              const d = await fetchDiagnostics(endpoint);
              add(
                d ? 'INFO' : 'WARN',
                `test: read diagnostics · ${d ? 'pass' : 'fail'} · ${Date.now() - t1}ms`,
              );
              if (d) {
                add('INFO', `test: agent ${d.version}, ${d.store.samplesRaw} stored samples`);
              }
            })();
            return;
          }
          add('INFO', 'test: resolve rendezvous · pass · 41ms');
          add('INFO', 'test: gather candidates · pass · 122ms');
          add('INFO', 'test: attempt direct · pass · 88ms');
          add('INFO', 'test: handshake · pass · 64ms');
          add('INFO', 'test: echo on control · pass · 35ms');
        }}
        style={{ marginTop: 24 }}
      />
      <ActionButton
        label="Simulate a 10 s outage"
        variant="tertiary"
        onPress={() => {
          goOffline();
          setTimeout(startTunnel, 10_000);
        }}
        style={{ marginTop: 8 }}
      />
    </Screen>
  );
}
