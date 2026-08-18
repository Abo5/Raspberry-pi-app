// Remote Shell (§11). TerminalSurface is always dark in both appearances.
//
// Two modes, chosen automatically:
//  - REAL: when the current Agent has a saved endpoint, bytes flow over the
//    Agent's WS /shell (a genuine PTY). Output is streamed; input is sent raw
//    and the PTY echoes it. ANSI escape sequences are stripped for a simple,
//    readable renderer (full xterm emulation is a later polish).
//  - SIM: the demo Pi uses canned responses that read the simulated metrics.
import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  KeyboardAvoidingView, Platform, Pressable, ScrollView, Text, TextInput, View,
} from 'react-native';
import * as LocalAuthentication from 'expo-local-authentication';
import { useTheme } from '../../theme';
import { type as t, mono } from '../../theme/typography';
import { useStore } from '../../store/useStore';
import { dark } from '../../theme/colors';
import { metricValue } from '../../sim/metrics';
import { fmtTemp } from '../../lib/format';
import { openLocalShell, ShellAttached, ShellHandle } from '../../net/localTransport';

const PROMPT = 'pi@pi5-livingroom:~ $';

// ---- simulated responder (demo Pi) ----
function respond(cmd: string): string[] {
  const now = Date.now();
  const c = cmd.trim();
  if (c === '') return [];
  if (c === 'vcgencmd measure_temp') return [`temp=${fmtTemp(metricValue('cpu.temp_c', now))}'C`];
  if (c === 'uptime') {
    return [
      ` ${new Date().toTimeString().slice(0, 8)} up 14 days,  2 users,  load average: ${metricValue('load.1m', now).toFixed(2)}, ${(metricValue('load.1m', now) * 0.9).toFixed(2)}, ${(metricValue('load.1m', now) * 0.8).toFixed(2)}`,
    ];
  }
  if (c === 'uname -a') return ['Linux pi5-livingroom 6.12.20-v8-16k+ #1 SMP PREEMPT aarch64 GNU/Linux'];
  if (c === 'free -h') {
    const used = metricValue('mem.used_pct', now) / 100;
    return [
      '               total        used        free      shared  buff/cache   available',
      `Mem:           7.9Gi       ${(used * 7.9).toFixed(1)}Gi       ${((1 - used) * 5).toFixed(1)}Gi       120Mi       2.6Gi       ${((1 - used) * 7.9).toFixed(1)}Gi`,
      'Swap:          511Mi          0B       511Mi',
    ];
  }
  if (c === 'df -h' || c === 'df -h /') {
    const used = Math.round(metricValue('disk.used_pct', now));
    return [
      'Filesystem      Size  Used Avail Use% Mounted on',
      `/dev/mmcblk0p2  118G   ${Math.round(1.18 * used)}G   ${Math.round(1.18 * (100 - used))}G  ${used}% /`,
    ];
  }
  if (c === 'ls') return ['Bookshelf  Desktop  Documents  Downloads  Music  Pictures  Public  Videos'];
  if (c.startsWith('sudo')) return ['sudo: this demo shell runs unprivileged'];
  if (c === 'help') return ['Demo PTY. Try: vcgencmd measure_temp · uptime · free -h · df -h · uname -a · ls · clear'];
  return [`bash: ${c.split(' ')[0]}: command not found`];
}

// Strip common ANSI/OSC escape sequences and bare CRs for the simple renderer.
function stripAnsi(s: string): string {
  return s
    // eslint-disable-next-line no-control-regex
    .replace(/\x1b\][0-9];[^\x07\x1b]*(\x07|\x1b\\)/g, '') // OSC (title etc.)
    // eslint-disable-next-line no-control-regex
    .replace(/\x1b\[[0-9;?]*[ -/]*[@-~]/g, '') // CSI
    // eslint-disable-next-line no-control-regex
    .replace(/\x1b[=>()][A-Za-z0-9]?/g, '')
    // eslint-disable-next-line no-control-regex
    .replace(/[\x00\x07\x08]/g, '')
    .replace(/\r\n/g, '\n')
    .replace(/\r/g, '');
}

export function ShellScreen() {
  const { c } = useTheme();
  const term = dark.terminal;
  const agentId = useStore((s) => s.currentAgentId);
  const endpoint = useStore((s) => (agentId ? s.endpoints[agentId] : undefined));
  const real = !!endpoint;

  const fontSize = useStore((s) => s.settings.terminalFontSize);
  // FR-043: the shell is a security-sensitive surface. When the setting is on,
  // nothing is opened until the device owner is confirmed — the PTY request is
  // not sent first and cancelled afterwards.
  const requireBio = useStore((s) => s.settings.requireBioShellDesktop);
  const [unlocked, setUnlocked] = useState(!requireBio);
  const [authFailed, setAuthFailed] = useState(false);

  const authenticate = useCallback(async () => {
    setAuthFailed(false);
    if (!(await LocalAuthentication.hasHardwareAsync())) {
      // No biometric hardware (e.g. the simulator): the passcode prompt below is
      // the fallback, and if that isn't available either we say so rather than
      // quietly dropping the requirement.
      const enrolled = await LocalAuthentication.isEnrolledAsync();
      if (!enrolled) {
        setAuthFailed(true);
        return;
      }
    }
    const res = await LocalAuthentication.authenticateAsync({
      promptMessage: `Open a shell on ${agentId ? 'this Pi' : 'the demo Pi'}`,
    });
    if (res.success) setUnlocked(true);
    else setAuthFailed(true);
  }, [agentId]);

  useEffect(() => {
    if (requireBio && !unlocked) void authenticate();
  }, [requireBio, unlocked, authenticate]);
  const [input, setInput] = useState('');
  const inputRef = useRef<TextInput>(null);
  const scrollRef = useRef<ScrollView>(null);

  // SIM buffer (store, so it persists across nav)
  const simBuffer = useStore((s) => s.shellBuffer);
  const appendShell = useStore((s) => s.appendShell);
  const setStore = useStore((s) => s.set);

  // REAL stream (local to the screen)
  const [realText, setRealText] = useState('');
  const shellRef = useRef<ShellHandle | null>(null);
  // The Pi keeps a dropped PTY alive for a grace period; remembering its id is
  // what lets leaving and coming back land in the *same* shell rather than a new
  // one. Kept in the store so it survives navigating away.
  const shellSessionId = useStore((s) => s.shellSessionId);
  const [attached, setAttached] = useState<ShellAttached | null>(null);

  useEffect(() => {
    if (!unlocked) return undefined;
    if (real && endpoint) {
      const resuming = shellSessionId ?? undefined;
      setRealText(resuming ? `Reconnecting to your session on ${endpoint.ip}…\n` : `Connecting to ${endpoint.ip}…\n`);
      const handle = openLocalShell(
        endpoint,
        {
          onData: (text) => setRealText((prev) => (prev + stripAnsi(text)).slice(-40000)),
          onClose: () =>
            setRealText(
              (prev) => prev + '\n[disconnected — your shell is held on the Pi for a short while]\n',
            ),
          onAttached: (info) => {
            setAttached(info);
            setStore({ shellSessionId: info.session });
          },
          // Notices are the Agent telling the truth about something (dropped
          // output, a refused reattach); they belong in the transcript.
          onNotice: (text) => setRealText((prev) => (prev + stripAnsi(text)).slice(-40000)),
        },
        resuming,
      );
      shellRef.current = handle;
      // best-effort initial resize
      handle.resize(96, 30);
      setStore({ shellSessionStartedAt: Date.now() });
      setTimeout(() => inputRef.current?.focus(), 400);
      return () => {
        // Detach, don't close: leaving the screen must not kill a running job.
        handle.detach();
        shellRef.current = null;
      };
    }
    // SIM init
    if (!useStore.getState().shellSessionStartedAt) {
      setStore({ shellSessionStartedAt: Date.now() });
      if (simBuffer.length === 0) {
        appendShell([
          'Linux pi5-livingroom 6.12.20-v8-16k+ aarch64',
          `Last login: ${new Date().toUTCString()}`,
          "Type 'help' for demo commands.",
        ]);
      }
    }
    setTimeout(() => inputRef.current?.focus(), 400);
    return undefined;
  }, [real, unlocked]);

  const lines = useMemo(() => (real ? realText.split('\n') : simBuffer), [real, realText, simBuffer]);

  useEffect(() => {
    scrollRef.current?.scrollToEnd({ animated: false });
  }, [lines.length, realText]);

  const submit = () => {
    const cmd = input;
    setInput('');
    if (real) {
      shellRef.current?.send(cmd + '\n'); // PTY echoes it back
      return;
    }
    if (cmd.trim() === 'clear') {
      setStore({ shellBuffer: [] });
      return;
    }
    appendShell([`${PROMPT} ${cmd}`, ...respond(cmd)]);
  };

  const sendKey = (k: string) => {
    if (real) {
      const map: Record<string, string> = { '^C': '\x03', '⎋': '\x1b', '⇥': '\t' };
      shellRef.current?.send(map[k] ?? k);
      inputRef.current?.focus();
      return;
    }
    if (k === '^C') {
      appendShell([`${PROMPT} ${input}^C`]);
      setInput('');
    } else if (k === '⎋' || k === '⇥') {
      // no-op in sim
    } else {
      setInput((s) => s + k);
    }
    inputRef.current?.focus();
  };

  const lineStyle = { fontFamily: mono, fontSize, lineHeight: Math.round(fontSize * 1.3), color: term.ansi[7] };

  if (!unlocked) {
    return (
      <View style={{ flex: 1, backgroundColor: term.ground, alignItems: 'center', justifyContent: 'center', padding: 32 }}>
        <Text style={[t.title3, { color: term.ansi[7], textAlign: 'center' }]}>
          Confirm it's you
        </Text>
        <Text style={[t.footnote, { color: term.ansi[7], textAlign: 'center', marginTop: 8 }]}>
          A shell can change anything on this Pi, so it needs your face or passcode
          first. You can turn this off in Settings → Security.
        </Text>
        {authFailed && (
          <Text style={[t.footnote, { color: c.status.warning, textAlign: 'center', marginTop: 12 }]}>
            Not confirmed — the shell was not opened.
          </Text>
        )}
        <Pressable
          onPress={() => void authenticate()}
          style={{
            marginTop: 20,
            paddingHorizontal: 20,
            height: 44,
            borderRadius: 10,
            borderWidth: 1,
            borderColor: c.border.strong,
            alignItems: 'center',
            justifyContent: 'center',
          }}
        >
          <Text style={[t.body, { color: c.accent.base }]}>Try again</Text>
        </Pressable>
      </View>
    );
  }

  return (
    <KeyboardAvoidingView
      style={{ flex: 1, backgroundColor: term.ground }}
      behavior={Platform.OS === 'ios' ? 'padding' : undefined}
      keyboardVerticalOffset={90}
    >
      {real && attached && !attached.sandboxed && (
        <Text
          style={{
            fontFamily: mono,
            fontSize: 11,
            color: term.ansi[3],
            paddingHorizontal: 8,
            paddingTop: 4,
          }}
        >
          This shell is not in its own systemd unit — sudo and /usr may behave
          differently from the console.
        </Text>
      )}
      <ScrollView ref={scrollRef} style={{ flex: 1 }} contentContainerStyle={{ paddingHorizontal: 8, paddingTop: 4 }}>
        {lines.map((line, i) => (
          <Text key={i} style={lineStyle}>
            {line}
          </Text>
        ))}
        {/* local input echo (both modes show what you're typing) */}
        <View style={{ flexDirection: 'row', alignItems: 'center', flexWrap: 'wrap' }}>
          {!real && <Text style={[lineStyle, { color: term.ansi[10] }]}>{PROMPT} </Text>}
          <Text style={lineStyle}>{input}</Text>
          <View style={{ width: Math.max(6, fontSize * 0.55), height: fontSize + 2, backgroundColor: term.cursor, marginLeft: 1 }} />
        </View>
        <TextInput
          ref={inputRef}
          value={input}
          onChangeText={setInput}
          onSubmitEditing={submit}
          blurOnSubmit={false}
          autoCapitalize="none"
          autoCorrect={false}
          style={{ position: 'absolute', opacity: 0, height: 1, width: 1 }}
        />
        <Pressable style={{ height: 200 }} onPress={() => inputRef.current?.focus()} />
      </ScrollView>

      {/* Keyboard accessory bar (§11.2) */}
      <ScrollView
        horizontal
        showsHorizontalScrollIndicator={false}
        keyboardShouldPersistTaps="always"
        style={{ maxHeight: 44, backgroundColor: c.surface.raised2, borderTopWidth: 1, borderTopColor: c.border.hairline }}
        contentContainerStyle={{ paddingHorizontal: 8, paddingVertical: 4, gap: 6 }}
      >
        {['⎋', '⇥', '^C', '|', '~', '/', '-', '_', 'sudo ', 'clear', 'end session'].map((k) => (
          <Pressable
            key={k}
            onPress={() => {
              if (k === 'end session') {
                // Deliberately end it, rather than leaving it held for reattach.
                shellRef.current?.close();
                setStore({ shellSessionId: null });
                setRealText((prev) => prev + '\n[session ended]\n');
                return;
              }
              if (k === 'clear' && !real) {
                setInput('clear');
                submit();
                return;
              }
              sendKey(k);
            }}
            hitSlop={6}
            style={({ pressed }) => ({
              minWidth: 44,
              height: 36,
              paddingHorizontal: 10,
              borderRadius: 8,
              backgroundColor: pressed ? c.surface.overlay : c.surface.raised,
              borderWidth: 1,
              borderColor: c.border.subtle,
              alignItems: 'center',
              justifyContent: 'center',
            })}
          >
            <Text style={[t.monoBody, { color: c.text.primary }]}>{k.trim()}</Text>
          </Pressable>
        ))}
      </ScrollView>
    </KeyboardAvoidingView>
  );
}
