import net from 'node:net';
import { expect } from 'expect';
import { PgSocket } from '../../src/protocol/pg-socket.js';
import {
  type WebSocketLike,
  WebSocketSocket,
} from '../../src/protocol/websocket-socket.js';

/** A WebSocket the test drives by hand. */
class FakeWebSocket implements WebSocketLike {
  binaryType = 'blob';
  readyState = 0;
  sent: Uint8Array[] = [];
  closedWith?: number;
  onopen: ((ev: any) => void) | null = null;
  onmessage: ((ev: { data: unknown }) => void) | null = null;
  onerror: ((ev: any) => void) | null = null;
  onclose: ((ev: { code: number; reason: string }) => void) | null = null;

  constructor(readonly url: string) {}

  open() {
    this.readyState = 1;
    this.onopen?.({});
  }

  receive(data: unknown) {
    this.onmessage?.({ data });
  }

  send(data: Uint8Array) {
    this.sent.push(data);
  }

  close(code?: number) {
    this.closedWith = code;
    this.readyState = 3;
    this.onclose?.({ code: code ?? 1005, reason: '' });
  }

  drop(code: number, reason = '') {
    this.readyState = 3;
    this.onclose?.({ code, reason });
  }
}

const tick = () => new Promise(resolve => setTimeout(resolve, 0));

describe('WebSocketSocket', () => {
  let ws: FakeWebSocket;
  let socket: WebSocketSocket;
  let events: string[];

  beforeEach(() => {
    events = [];
    socket = new WebSocketSocket('wss://relay.test/db', url => {
      ws = new FakeWebSocket(url);
      return ws;
    });
    for (const name of ['connect', 'error', 'close'])
      socket.on(name, (arg?: any) =>
        events.push(name === 'error' ? `error: ${arg.message}` : name),
      );
  });

  it('should open the URL it was given, whatever connect() is passed', () => {
    // PgSocket passes the port and host it would give a TCP socket.
    (socket.connect as (...args: unknown[]) => unknown)(5432, 'ignored-host');
    expect(ws.url).toStrictEqual('wss://relay.test/db');
    expect(ws.binaryType).toStrictEqual('arraybuffer');
    expect(socket.writable).toStrictEqual(false);
    ws.open();
    expect(events).toStrictEqual(['connect']);
    expect(socket.writable).toStrictEqual(true);
  });

  it('should send each write as one binary frame and confirm it', async () => {
    socket.connect();
    ws.open();
    const confirmed: unknown[] = [];
    expect(
      socket.write(Buffer.from([1, 2, 3]), err => confirmed.push(err)),
    ).toStrictEqual(true);
    expect(socket.write('ab')).toStrictEqual(true);
    await tick();
    expect(ws.sent.map(b => Array.from(b))).toStrictEqual([
      [1, 2, 3],
      [97, 98],
    ]);
    expect(confirmed).toStrictEqual([null]);
  });

  it('should refuse a write before the WebSocket is open', async () => {
    socket.connect();
    let error: Error | undefined;
    expect(socket.write(Buffer.from([1]), err => (error = err!))).toStrictEqual(
      false,
    );
    await tick();
    expect(error?.message).toMatch(/not open/);
    expect(ws.sent).toStrictEqual([]);
  });

  it('should hand binary frames over as Buffers, from an ArrayBuffer or a view', () => {
    socket.connect();
    ws.open();
    const got: Buffer[] = [];
    socket.on('data', (b: Buffer) => got.push(b));
    ws.receive(new Uint8Array([1, 2]).buffer);
    const backing = new Uint8Array([9, 3, 4, 9]);
    ws.receive(new Uint8Array(backing.buffer, 1, 2));
    expect(got.map(b => Buffer.isBuffer(b))).toStrictEqual([true, true]);
    expect(got.map(b => Array.from(b))).toStrictEqual([
      [1, 2],
      [3, 4],
    ]);
  });

  it('should hold frames back while paused and release them in order', () => {
    socket.connect();
    ws.open();
    const got: number[] = [];
    socket.on('data', (b: Buffer) => got.push(b[0]));
    ws.receive(new Uint8Array([1]).buffer);
    socket.pause();
    ws.receive(new Uint8Array([2]).buffer);
    ws.receive(new Uint8Array([3]).buffer);
    expect(got).toStrictEqual([1]);
    socket.resume();
    ws.receive(new Uint8Array([4]).buffer);
    expect(got).toStrictEqual([1, 2, 3, 4]);
  });

  it('should treat a text frame as a broken relay', async () => {
    socket.connect();
    ws.open();
    ws.receive('not binary');
    await tick();
    expect(events).toStrictEqual([
      'connect',
      expect.stringMatching(/text frame/) as any,
      'close',
    ]);
    expect(socket.destroyed).toStrictEqual(true);
  });

  it('should report a failure once, though a browser fires error and then close', async () => {
    socket.connect();
    ws.onerror?.({});
    ws.drop(1006);
    await tick();
    expect(events).toStrictEqual([
      'error: WebSocket error on wss://relay.test/db',
      'close',
    ]);
  });

  it('should report an abnormal close that came without an error event', async () => {
    socket.connect();
    ws.open();
    ws.drop(1011, 'upstream went away');
    await tick();
    expect(events).toStrictEqual([
      'connect',
      'error: WebSocket to wss://relay.test/db closed with code 1011: upstream went away',
      'close',
    ]);
  });

  it('should close quietly when destroyed, and only once', async () => {
    socket.connect();
    ws.open();
    socket.destroy();
    socket.destroy();
    await tick();
    expect(ws.closedWith).toStrictEqual(1000);
    expect(events).toStrictEqual(['connect', 'close']);
    expect(socket.destroyed).toStrictEqual(true);
    expect(socket.writable).toStrictEqual(false);
  });

  it('should send a last frame on end() and then close', async () => {
    socket.connect();
    ws.open();
    let done = false;
    socket.end(Buffer.from([7]), () => (done = true));
    await tick();
    expect(ws.sent.map(b => Array.from(b))).toStrictEqual([[7]]);
    expect(done).toStrictEqual(true);
    expect(ws.closedWith).toStrictEqual(1000);
  });

  it('should report a runtime without a WebSocket as an error, not a throw', async () => {
    const s = new WebSocketSocket('wss://relay.test', () => {
      throw new Error('no WebSocket here');
    });
    const seen: string[] = [];
    s.on('error', (e: Error) => seen.push(e.message));
    s.on('close', () => seen.push('close'));
    expect(() => s.connect()).not.toThrow();
    await tick();
    expect(seen).toStrictEqual(['no WebSocket here', 'close']);
  });

  it('should fire the timeout callback, and not after setTimeout(0)', async () => {
    let fired = 0;
    socket.setTimeout(5, () => fired++);
    await new Promise(resolve => setTimeout(resolve, 20));
    expect(fired).toStrictEqual(1);
    socket.setTimeout(5, () => fired++);
    socket.setTimeout(0);
    await new Promise(resolve => setTimeout(resolve, 20));
    expect(fired).toStrictEqual(1);
  });

  it('should answer the no-op calls PgSocket makes on every socket', () => {
    expect(socket.setNoDelay()).toBe(socket);
    expect(socket.setKeepAlive()).toBe(socket);
    expect(() => {
      socket.cork();
      socket.uncork();
    }).not.toThrow();
  });
});

describe('PgSocket with a WebSocket host', () => {
  it('should refuse PostgreSQL-level TLS over the relay', () => {
    for (const tlsOption of [
      { ssl: {} },
      { requireSSL: true },
      { sslNegotiation: 'direct' as const, ssl: {} },
    ]) {
      const s = new PgSocket({ host: 'wss://relay.test', ...tlsOption });
      expect(() => s.connect()).toThrow(/wss:\/\/ address for encryption/);
    }
  });

  it('should refuse it when any host in the list is a relay', () => {
    const s = new PgSocket({
      hosts: [{ host: 'db1' }, { host: 'ws://relay.test' }],
      requireSSL: true,
    });
    expect(() => s.connect()).toThrow(/over a WebSocket relay/);
  });

  it('should choose the socket by the host it is for', () => {
    const s = new PgSocket({});
    const ws = (s as any)._createSocket({ host: 'WSS://relay.test/pg' });
    expect(ws).toBeInstanceOf(WebSocketSocket);
    ws.destroy();
    const tcp = (s as any)._createSocket({ host: 'db.example.com' });
    expect(tcp).toBeInstanceOf(net.Socket);
    tcp.destroy();
  });
});
