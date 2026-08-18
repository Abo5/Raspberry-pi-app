// The shell wire protocol as the client sees it. The property under test: an
// Agent control frame must never be printed into the terminal, and PTY output
// must never be swallowed as a control frame.
import { openLocalShell, ShellAttached } from '../net/localTransport';

declare const globalThis: { WebSocket: unknown };

const EP = { ip: '10.0.0.5', port: '8443', token: 'TOK' };

/** A WebSocket stand-in whose handlers we can fire by hand. */
class FakeSocket {
  static OPEN = 1;
  static last: FakeSocket;
  url: string;
  readyState = 1;
  binaryType = '';
  sent: (string | ArrayBuffer)[] = [];
  closed = false;
  onmessage: ((e: { data: unknown }) => void) | null = null;
  onclose: (() => void) | null = null;

  constructor(url: string) {
    this.url = url;
    FakeSocket.last = this;
  }
  send(data: string | ArrayBuffer) {
    this.sent.push(data);
  }
  close() {
    this.closed = true;
  }
  /** Deliver a text (control) frame. */
  text(obj: unknown) {
    this.onmessage?.({ data: typeof obj === 'string' ? obj : JSON.stringify(obj) });
  }
  /** Deliver a binary (PTY output) frame. */
  binary(s: string) {
    this.onmessage?.({ data: new TextEncoder().encode(s).buffer });
  }
}

beforeEach(() => {
  (globalThis as any).WebSocket = FakeSocket;
});

function open(resume?: string) {
  const data: string[] = [];
  const notices: string[] = [];
  let attached: ShellAttached | null = null;
  let closed = false;
  const handle = openLocalShell(
    EP,
    {
      onData: (t) => data.push(t),
      onNotice: (t) => notices.push(t),
      onAttached: (i) => {
        attached = i;
      },
      onClose: () => {
        closed = true;
      },
    },
    resume,
  );
  return {
    handle,
    ws: FakeSocket.last,
    data,
    notices,
    get attached() {
      return attached;
    },
    get closed() {
      return closed;
    },
  };
}

describe('openLocalShell', () => {
  it('carries the token, and the session id only when resuming', () => {
    const a = open();
    expect(a.ws.url).toContain('token=TOK');
    expect(a.ws.url).not.toContain('session=');

    const b = open('sh-123-1');
    expect(b.ws.url).toContain('session=sh-123-1');
  });

  it('treats binary frames as terminal output', () => {
    const s = open();
    s.ws.binary('total 24\r\n');
    expect(s.data).toEqual(['total 24\r\n']);
  });

  it('routes the attach control frame to onAttached, never to the terminal', () => {
    const s = open();
    s.ws.text({ session: 'sh-1', reattached: true, unit: 'raspberry-shell-sh-1', sandboxed: true });
    expect(s.attached).toEqual({
      session: 'sh-1',
      reattached: true,
      unit: 'raspberry-shell-sh-1',
      sandboxed: true,
    });
    expect(s.data).toEqual([]); // the JSON must not appear as output
  });

  it('reports a shell that got no systemd unit as not sandboxed', () => {
    const s = open();
    s.ws.text({ session: 'sh-2', reattached: false, unit: null, sandboxed: false });
    expect(s.attached?.sandboxed).toBe(false);
    expect(s.attached?.unit).toBeNull();
  });

  it('surfaces a notice to the user without treating it as output', () => {
    const s = open();
    s.ws.text({ notice: '\r\n[3 chunks of output dropped]\r\n' });
    expect(s.notices).toEqual(['\r\n[3 chunks of output dropped]\r\n']);
    expect(s.data).toEqual([]);
  });

  it('ignores an unrecognised control frame rather than printing it', () => {
    const s = open();
    s.ws.text({ somethingNew: 42 });
    expect(s.data).toEqual([]);
    expect(s.notices).toEqual([]);
  });

  it('falls back to showing raw text from an Agent that is not sending JSON', () => {
    const s = open();
    s.ws.text('plain old output');
    expect(s.data).toEqual(['plain old output']);
  });

  it('detach leaves the PTY alive on the Pi; close asks the Pi to end it', () => {
    const a = open();
    a.handle.detach();
    expect(a.ws.sent).toEqual([]); // nothing asked of the Pi
    expect(a.ws.closed).toBe(true);

    const b = open();
    b.handle.close();
    expect(JSON.parse(b.ws.sent[0] as string)).toEqual({ close: true });
    expect(b.ws.closed).toBe(true);
  });

  it('sends a resize as a control frame', () => {
    const s = open();
    s.handle.resize(120, 40);
    expect(JSON.parse(s.ws.sent[0] as string)).toEqual({ resize: { cols: 120, rows: 40 } });
  });

  it('reports the socket closing so the screen can say the session is held', () => {
    const s = open();
    s.ws.onclose?.();
    expect(s.closed).toBe(true);
  });
});
