import { expect } from 'expect';
import {
  Connection,
  ConnectionLostError,
  ConnectionState,
  type GatewayTokenStore,
  Pool,
  type ReconnectContext,
} from 'postgrejs';

/*
 * The client side of postgrejs-gateway's sessions, against a gateway faked
 * as a global WebSocket: it logs every connection in at once, hands out a
 * token when told to, and can close a WebSocket with any code.
 */

const TOKEN_PARAMETER = 'postgrejs.gateway_token';

function message(kind: string, body: Buffer = Buffer.alloc(0)): Buffer {
  const head = Buffer.alloc(5);
  head.write(kind, 0, 'latin1');
  head.writeUInt32BE(body.length + 4, 1);
  return Buffer.concat([head, body]);
}

const cstring = (...parts: string[]) =>
  Buffer.from(parts.map(p => p + '\0').join(''));

function int32s(...values: number[]): Buffer {
  const b = Buffer.alloc(values.length * 4);
  values.forEach((v, i) => b.writeInt32BE(v, i * 4));
  return b;
}

/** How the fake gateway behaves, changed by each test as it goes. */
const gateway = {
  /** The token handed out at the next login, none when undefined. */
  issue: undefined as string | undefined,
  /** Tokens closed with `refuseWith` before PostgreSQL would see them. */
  refused: new Set<string>(),
  refuseWith: 4003,
  /** Opens fail with close code 1011 while this is above zero. */
  unreachable: 0,
  /** What ReadyForQuery reports. */
  status: 'I',
  /** An ErrorResponse instead of a login when set. */
  loginError: false,
  /** The startup goes unanswered when set. */
  silent: false,
  /** Statements starting with this fail with an ErrorResponse. */
  failSql: '',
  /** Statements starting with this get no answer. */
  holdSql: '',
  sockets: [] as FakeGatewaySocket[],
  nextPid: 100,
  reset() {
    this.issue = undefined;
    this.refused = new Set();
    this.refuseWith = 4003;
    this.unreachable = 0;
    this.status = 'I';
    this.loginError = false;
    this.silent = false;
    this.failSql = '';
    this.holdSql = '';
    this.sockets = [];
  },
};

class FakeGatewaySocket {
  binaryType = 'blob';
  readyState = 0;
  closedWith?: number;
  /** The type of every message the client sent after its startup. */
  received: string[] = [];
  /** The SQL of every Query and Parse the client sent. */
  sql: string[] = [];
  /** The LISTEN statements among them. */
  get listens(): string[] {
    return this.sql.filter(q => q.startsWith('LISTEN'));
  }
  started = false;
  /** The parameters of the client's StartupMessage. */
  startup: Record<string, string> = {};
  /** Everything the client sent. */
  sent: Buffer[] = [];
  onopen: ((ev: any) => void) | null = null;
  onmessage: ((ev: { data: unknown }) => void) | null = null;
  onerror: ((ev: any) => void) | null = null;
  onclose: ((ev: { code: number; reason: string }) => void) | null = null;

  constructor(
    readonly url: string,
    readonly protocols?: string[],
  ) {
    gateway.sockets.push(this);
    setTimeout(() => {
      if (gateway.unreachable > 0) {
        gateway.unreachable--;
        this.drop(1011, 'upstream unreachable');
        return;
      }
      this.readyState = 1;
      this.onopen?.({});
    }, 0);
  }

  get token(): string | undefined {
    return this.protocols
      ?.find(p => p.startsWith('postgrejs.token.'))
      ?.slice('postgrejs.token.'.length);
  }

  send(data: Uint8Array) {
    const buf = Buffer.from(data);
    this.sent.push(buf);
    if (!this.started) {
      this.started = true;
      // A cancel request: 16 bytes, and nothing comes back.
      if (buf.length === 16) return;
      const fields = buf.toString('utf8', 8, buf.length - 1).split('\0');
      for (let i = 0; i + 1 < fields.length; i += 2)
        this.startup[fields[i]] = fields[i + 1];
      const token = this.token;
      if (token && gateway.refused.has(token)) {
        setTimeout(() => this.drop(gateway.refuseWith, 'refused'), 0);
        return;
      }
      this.login();
      return;
    }
    let pos = 0;
    let reply: Buffer[] = [];
    let failed = false;
    let held = false;
    while (pos < buf.length) {
      const kind = String.fromCharCode(buf[pos]);
      const len = buf.readUInt32BE(pos + 1);
      const body = buf.subarray(pos + 5, pos + 1 + len);
      pos += 1 + len;
      this.received.push(kind);
      if (kind === 'Q') {
        const sql = body.toString('utf8', 0, body.length - 1);
        this.sql.push(sql);
        reply.push(message('C', cstring(sql.split(' ')[0].toUpperCase())));
        reply.push(message('Z', Buffer.from(gateway.status)));
      } else if (kind === 'P') {
        const name = body.indexOf(0);
        const sql = body.toString('utf8', name + 1, body.indexOf(0, name + 1));
        this.sql.push(sql);
        if (gateway.holdSql && sql.startsWith(gateway.holdSql)) held = true;
        if (gateway.failSql && sql.startsWith(gateway.failSql)) {
          failed = true;
          reply.push(message('E', cstring('SERROR', 'C42000', 'Mrefused', '')));
        } else reply.push(message('1'));
      } else if (failed && kind !== 'S') {
        // Skipped until Sync, as after any error.
      } else if (kind === 'B') reply.push(message('2'));
      else if (kind === 'D') reply.push(message('n'));
      else if (kind === 'E')
        reply.push(
          message(
            'C',
            cstring(this.sql[this.sql.length - 1].split(' ')[0].toUpperCase()),
          ),
        );
      else if (kind === 'S') {
        if (held) return;
        reply.push(message('Z', Buffer.from(gateway.status)));
        this.push(Buffer.concat(reply));
        reply = [];
      }
    }
    if (reply.length) this.push(Buffer.concat(reply));
  }

  close(code?: number) {
    if (this.readyState === 3) return;
    this.closedWith = code;
    this.readyState = 3;
    setTimeout(() => this.onclose?.({ code: code ?? 1005, reason: '' }), 0);
  }

  /** The gateway closes the WebSocket. */
  drop(code: number, reason = '') {
    if (this.readyState === 3) return;
    this.readyState = 3;
    this.onclose?.({ code, reason });
  }

  /** The gateway sends a message of its own, a renewed token for one. */
  push(data: Buffer) {
    setTimeout(() => {
      if (this.readyState === 1)
        this.onmessage?.({
          data: data.buffer.slice(
            data.byteOffset,
            data.byteOffset + data.byteLength,
          ),
        });
    }, 0);
  }

  protected login() {
    if (gateway.silent) return;
    if (gateway.loginError) {
      this.push(
        Buffer.concat([
          message('R', int32s(0)),
          message(
            'E',
            cstring('SFATAL', 'C3D000', 'Mdatabase "shop" does not exist', ''),
          ),
        ]),
      );
      return;
    }
    const parts = [
      message('R', int32s(0)),
      message('S', cstring('server_version', '18.1')),
      message('K', int32s(gateway.nextPid++, 7)),
    ];
    if (gateway.issue)
      parts.push(message('S', cstring(TOKEN_PARAMETER, gateway.issue)));
    parts.push(message('Z', Buffer.from('I')));
    this.push(Buffer.concat(parts));
  }
}

const tick = (ms = 20) => new Promise(resolve => setTimeout(resolve, ms));

/** Resolves with the arguments of the first emission of `event`. */
function once(emitter: any, event: string, ms = 2000): Promise<any[]> {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(
      () => reject(new Error(`timed out waiting for '${event}'`)),
      ms,
    );
    emitter.once(event, (...args: any[]) => {
      clearTimeout(timer);
      resolve(args);
    });
  });
}

function memoryStore(token?: string): GatewayTokenStore {
  return {
    get: () => token,
    set: t => {
      token = t;
    },
  };
}

const HOST = 'wss://gateway.test';

describe('Gateway sessions', () => {
  let saved: unknown;

  before(() => {
    saved = (globalThis as any).WebSocket;
    (globalThis as any).WebSocket = FakeGatewaySocket;
  });
  after(() => {
    (globalThis as any).WebSocket = saved;
  });
  beforeEach(() => gateway.reset());

  describe('the token', () => {
    it('should keep it in the store and out of sessionParameters, and take a renewal', async () => {
      gateway.issue = 'tok-1';
      const store = memoryStore();
      const connection = new Connection({
        host: HOST,
        gatewayTokenStore: store,
      });
      await connection.connect();
      expect(store.get()).toStrictEqual('tok-1');
      expect(connection.sessionParameters).toStrictEqual({
        server_version: '18.1',
      });
      gateway.sockets[0].push(message('S', cstring(TOKEN_PARAMETER, 'tok-2')));
      await tick();
      expect(store.get()).toStrictEqual('tok-2');
      expect(connection.sessionParameters[TOKEN_PARAMETER]).toBeUndefined();
      await connection.close();
    });

    it('should present it on the next connection, and on no cancel request', async () => {
      gateway.issue = 'tok-1';
      const connection = new Connection(HOST);
      await connection.connect();
      expect(gateway.sockets[0].protocols).toBeUndefined();
      await connection.cancel();
      expect(gateway.sockets[1].protocols).toBeUndefined();
      await connection.close();
      await connection.connect();
      expect(gateway.sockets[2].protocols).toStrictEqual([
        'postgrejs.v1',
        'postgrejs.token.tok-1',
      ]);
      await connection.close();
    });

    it('should keep one token for each connection unless given a store', async () => {
      gateway.issue = 'tok-1';
      const a = new Connection(HOST);
      const b = new Connection(HOST);
      await a.connect();
      await b.connect();
      expect(gateway.sockets[1].protocols).toBeUndefined();
      expect(a.config.gatewayTokenStore).not.toBe(b.config.gatewayTokenStore);
      await a.close();
      await b.close();
    });

    it('should share one token among the connections of a pool', async () => {
      gateway.issue = 'tok-1';
      const pool = new Pool({ host: HOST, max: 2 });
      try {
        const first = await pool.acquire();
        const second = await pool.acquire();
        expect(gateway.sockets[0].token).toBeUndefined();
        expect(gateway.sockets[1].token).toStrictEqual('tok-1');
        await first.close();
        await second.close();
      } finally {
        await pool.close(0);
      }
    });

    for (const code of [4003, 1008]) {
      it(`should log in again without a token closed with ${code} at login`, async () => {
        gateway.issue = 'fresh';
        gateway.refused.add('stale');
        gateway.refuseWith = code;
        const store = memoryStore('stale');
        const connection = new Connection({
          host: HOST,
          gatewayTokenStore: store,
        });
        await connection.connect();
        expect(gateway.sockets.map(s => s.token)).toStrictEqual([
          'stale',
          undefined,
        ]);
        expect(store.get()).toStrictEqual('fresh');
        await connection.close();
      });
    }

    it('should not log in again when the connection had no token to forget', async () => {
      // The gateway would not close a login without a token with 4003;
      // if something did, the error is the caller's to see.
      gateway.silent = true;
      const connection = new Connection(HOST);
      const connecting = connection.connect();
      await tick();
      gateway.sockets[0].drop(4003, 'session ended');
      await expect(connecting).rejects.toThrow('closed with code 4003');
      expect(gateway.sockets.length).toStrictEqual(1);
    });
  });

  describe('an access token', () => {
    const ACCESS = 'postgrejs.access_token';

    it('should be sent in the startup, with no user unless one is given', async () => {
      const connection = new Connection({
        host: HOST,
        database: 'shop',
        accessToken: 'pgat_abc',
      });
      await connection.connect();
      expect(gateway.sockets[0].startup).toMatchObject({
        user: '',
        database: 'shop',
        [ACCESS]: 'pgat_abc',
      });
      await connection.close();

      const named = new Connection({
        host: HOST,
        user: 'kiosk',
        accessToken: 'pgat_abc',
      });
      await named.connect();
      expect(gateway.sockets[1].startup.user).toStrictEqual('kiosk');
      await named.close();
    });

    it('should be asked of the function at every login without a session to join', async () => {
      gateway.issue = 'tok-1';
      let asked = 0;
      const connection = new Connection({
        host: HOST,
        accessToken: async () => {
          await tick(1);
          return `jwt-${++asked}`;
        },
      });
      await connection.connect();
      expect(gateway.sockets[0].startup[ACCESS]).toStrictEqual('jwt-1');
      await connection.close();

      // The session's token is presented, and the access token is not needed.
      await connection.connect();
      expect(gateway.sockets[1].token).toStrictEqual('tok-1');
      expect(gateway.sockets[1].startup[ACCESS]).toBeUndefined();
      await connection.close();

      // Once the gateway refuses the session's token, the login is made again
      // with a new access token.
      gateway.refused.add('tok-1');
      gateway.issue = undefined;
      await connection.connect();
      expect(gateway.sockets[2].startup[ACCESS]).toBeUndefined();
      expect(gateway.sockets[3].token).toBeUndefined();
      expect(gateway.sockets[3].startup[ACCESS]).toStrictEqual('jwt-2');
      expect(asked).toStrictEqual(2);
      await connection.close();
    });

    it('should send no startup when the connection closed while it was asked', async () => {
      let release: (token: string) => void = () => undefined;
      const connection = new Connection({
        host: HOST,
        accessToken: () => new Promise<string>(resolve => (release = resolve)),
      });
      const connecting = connection.connect();
      await tick();
      await connection.close(0);
      await expect(connecting).rejects.toThrow('Connection closed');
      release('jwt-late');
      await tick();
      expect(
        gateway.sockets[0].sent.some(b => b.includes('jwt-late')),
      ).toStrictEqual(false);
    });

    it('should fail the connect when the function throws', async () => {
      const connection = new Connection({
        host: HOST,
        accessToken: () => {
          throw new Error('signed out');
        },
      });
      await expect(connection.connect()).rejects.toThrow('signed out');
    });

    it('should not be sent to a host that is not a gateway', async () => {
      for (const host of ['db.example.com', `${HOST},db.example.com`]) {
        const connection = new Connection({ host, accessToken: 'pgat_abc' });
        await expect(connection.connect()).rejects.toThrow(
          'accessToken is sent only to a postgrejs-gateway',
        );
      }
    });
  });

  describe('a connect() under way', () => {
    it('should fail when close() is called during the login', async () => {
      const connection = new Connection(HOST);
      gateway.silent = true;
      const connecting = connection.connect();
      while (!gateway.sockets[0]?.started) await tick(1);
      await connection.close();
      await expect(connecting).rejects.toThrow('Connection closed');
      expect(connection.state).toStrictEqual(ConnectionState.CLOSED);
      // Nothing of the failed try is left to answer the next one.
      gateway.silent = false;
      await connection.connect();
      expect(connection.state).toStrictEqual(ConnectionState.READY);
      await connection.close();
    });

    it('should fail when the gateway closes normally during the login', async () => {
      const connection = new Connection(HOST);
      gateway.silent = true;
      const connecting = connection.connect();
      while (!gateway.sockets[0]?.started) await tick(1);
      gateway.sockets[0].drop(1000);
      await expect(connecting).rejects.toBeInstanceOf(ConnectionLostError);
      expect(connection.state).toStrictEqual(ConnectionState.CLOSED);
    });
  });

  describe('a session the gateway ended', () => {
    it('should be reported as sessionEnded, forget the token and not reconnect', async () => {
      gateway.issue = 'tok-1';
      const store = memoryStore();
      const hook = (): number => 0;
      let called = 0;
      const connection = new Connection({
        host: HOST,
        gatewayTokenStore: store,
        reconnect: () => {
          called++;
          return hook();
        },
      });
      await connection.connect();
      const closed = once(connection, 'close');
      gateway.sockets[0].drop(4003, 'session ended');
      const [reason] = await closed;
      expect(reason).toBeInstanceOf(ConnectionLostError);
      expect(reason.sessionEnded).toStrictEqual(true);
      expect(reason.cause.closeCode).toStrictEqual(4003);
      expect(store.get()).toBeUndefined();
      await tick();
      expect(called).toStrictEqual(0);
      expect(gateway.sockets.length).toStrictEqual(1);
    });

    it('should not be what an ordinary loss reports', async () => {
      const connection = new Connection(HOST);
      await connection.connect();
      const closed = once(connection, 'close');
      gateway.sockets[0].drop(1006);
      const [reason] = await closed;
      expect(reason.sessionEnded).toStrictEqual(false);
    });
  });

  describe('logout', () => {
    it('should terminate, close with code 4001 and forget the token', async () => {
      gateway.issue = 'tok-1';
      const store = memoryStore();
      const connection = new Connection({
        host: HOST,
        gatewayTokenStore: store,
      });
      await connection.connect();
      await connection.close({ logout: true });
      expect(gateway.sockets[0].received.at(-1)).toStrictEqual('X');
      expect(gateway.sockets[0].closedWith).toStrictEqual(4001);
      expect(store.get()).toBeUndefined();
    });

    it('should only forget the token of a connection already closed', async () => {
      const store = memoryStore('tok-1');
      const connection = new Connection({
        host: HOST,
        gatewayTokenStore: store,
      });
      await connection.close({ logout: true });
      expect(store.get()).toBeUndefined();
      expect(gateway.sockets.length).toStrictEqual(0);
    });

    it('should close a plain close() with code 1000', async () => {
      const connection = new Connection(HOST);
      await connection.connect();
      await connection.close({ terminateWait: 0 });
      expect(gateway.sockets[0].closedWith).toStrictEqual(1000);
    });

    it('should close every connection of a pool with 4001', async () => {
      gateway.issue = 'tok-1';
      const store = memoryStore();
      const pool = new Pool({ host: HOST, max: 2, gatewayTokenStore: store });
      const first = await pool.acquire();
      const second = await pool.acquire();
      await first.close();
      await second.close();
      await pool.close({ logout: true, terminateWait: 0 });
      expect(gateway.sockets.map(s => s.closedWith)).toStrictEqual([
        4001, 4001,
      ]);
      expect(store.get()).toBeUndefined();
    });

    it('should close a pooled connection instead of returning it', async () => {
      gateway.issue = 'tok-1';
      const pool = new Pool({ host: HOST, max: 2 });
      try {
        const connection = await pool.acquire();
        const destroyed = once(pool, 'destroy');
        await connection.close({ logout: true });
        await destroyed;
        expect(gateway.sockets[0].closedWith).toStrictEqual(4001);
        expect(pool.totalConnections).toStrictEqual(0);
        expect(pool.config.gatewayTokenStore!.get()).toBeUndefined();
      } finally {
        await pool.close(0);
      }
    });
  });

  describe('the reconnect hook', () => {
    it('should reconnect with the token and listen again', async () => {
      gateway.issue = 'tok-1';
      const calls: ReconnectContext[] = [];
      const connection = new Connection({
        host: HOST,
        reconnect: context => {
          calls.push(context);
          return 0;
        },
      });
      const events: string[] = [];
      for (const name of ['error', 'close', 'reconnect'])
        connection.on(name as any, () => events.push(name));
      await connection.connect();
      await connection.listen('orders', () => undefined);
      const reconnected = once(connection, 'reconnect');
      gateway.sockets[0].drop(1006);
      expect(await reconnected).toStrictEqual([{ attempt: 1 }]);
      expect(events).toStrictEqual(['error', 'close', 'reconnect']);
      expect(calls).toHaveLength(1);
      expect(calls[0].attempt).toStrictEqual(1);
      expect(calls[0].error).toBeInstanceOf(ConnectionLostError);
      expect(calls[0].inTransaction).toStrictEqual(false);
      expect(gateway.sockets[1].token).toStrictEqual('tok-1');
      expect(gateway.sockets[1].listens).toStrictEqual(['LISTEN "orders"']);
      await connection.close();
    });

    it('should tell the hook a transaction was open', async () => {
      const calls: ReconnectContext[] = [];
      const connection = new Connection({
        host: HOST,
        reconnect: context => {
          calls.push(context);
          return false;
        },
      });
      await connection.connect();
      gateway.status = 'T';
      await connection.execute('begin');
      expect(connection.inTransaction).toStrictEqual(true);
      gateway.sockets[0].drop(1006);
      await tick();
      expect(calls[0].inTransaction).toStrictEqual(true);
    });

    it('should start the new session outside the lost transaction', async () => {
      const connection = new Connection({
        host: HOST,
        schema: 'app',
        autoCommit: false,
        reconnect: () => 0,
      });
      await connection.connect();
      gateway.status = 'T';
      await connection.execute('begin');
      gateway.status = 'I';
      const reconnected = once(connection, 'reconnect');
      gateway.sockets[0].drop(1006);
      await reconnected;
      expect(connection.inTransaction).toStrictEqual(false);
      // The startup command runs without a savepoint, and the next
      // statement opens a transaction of its own.
      await connection.execute('insert into t values (1)');
      const sql = gateway.sockets[1].sql;
      expect(sql).toHaveLength(3);
      expect(sql[0]).toMatch(/^SET search_path = 'app';/);
      expect(sql.slice(1)).toStrictEqual(['BEGIN', 'insert into t values (1)']);
      await connection.close();
    });

    it('should ask again with the next attempt and the error when a try fails', async () => {
      const calls: ReconnectContext[] = [];
      const connection = new Connection({
        host: HOST,
        reconnect: context => {
          calls.push(context);
          return context.attempt < 3 ? 0 : false;
        },
      });
      await connection.connect();
      gateway.unreachable = 1;
      const reconnected = once(connection, 'reconnect');
      gateway.sockets[0].drop(1006);
      expect(await reconnected).toStrictEqual([{ attempt: 2 }]);
      expect(calls.map(c => c.attempt)).toStrictEqual([1, 2]);
      expect(calls[1].error.message).toContain('closed with code 1011');
      await connection.close();
    });

    it('should try again when listening again fails', async () => {
      const calls: ReconnectContext[] = [];
      const connection = new Connection({
        host: HOST,
        reconnect: context => {
          calls.push(context);
          return context.attempt < 3 ? 0 : false;
        },
      });
      await connection.connect();
      await connection.listen('orders', () => undefined);
      const reconnected = once(connection, 'reconnect');
      gateway.sockets[0].drop(1006);
      // The next socket opens and logs in, then goes before LISTEN.
      const timer = setInterval(() => {
        const s = gateway.sockets[1];
        if (s?.started) {
          clearInterval(timer);
          s.drop(1006);
        }
      }, 0);
      expect(await reconnected).toStrictEqual([{ attempt: 2 }]);
      expect(calls[1].error).toBeInstanceOf(Error);
      expect(gateway.sockets[2].listens).toStrictEqual(['LISTEN "orders"']);
      await connection.close();
    });

    it('should close and try again when LISTEN fails on a connection that is up', async () => {
      const calls: ReconnectContext[] = [];
      const connection = new Connection({
        host: HOST,
        reconnect: context => {
          calls.push(context);
          if (context.attempt === 2) gateway.failSql = '';
          return 0;
        },
      });
      await connection.connect();
      await connection.listen('orders', () => undefined);
      gateway.failSql = 'LISTEN';
      const reconnected = once(connection, 'reconnect');
      gateway.sockets[0].drop(1006);
      expect(await reconnected).toStrictEqual([{ attempt: 2 }]);
      expect(calls[1].error.message).toStrictEqual('refused');
      expect(gateway.sockets[1].closedWith).toStrictEqual(1000);
      expect(gateway.sockets[2].listens).toStrictEqual(['LISTEN "orders"']);
      await connection.close();
    });

    it('should stop a try under way when close() is called', async () => {
      let called = 0;
      const connection = new Connection({
        host: HOST,
        reconnect: () => {
          called++;
          return 0;
        },
      });
      let reconnected = false;
      connection.on('reconnect', () => (reconnected = true));
      await connection.connect();
      gateway.silent = true;
      gateway.sockets[0].drop(1006);
      while (!gateway.sockets[1]?.started) await tick(1);
      await connection.close();
      await tick();
      expect(called).toStrictEqual(1);
      expect(reconnected).toStrictEqual(false);
      expect(connection.state).toStrictEqual(ConnectionState.CLOSED);
      // The caller's own connect() later does not revive the stopped try.
      gateway.silent = false;
      await connection.connect();
      await tick();
      expect(reconnected).toStrictEqual(false);
      await connection.close();
    });

    it('should stop when close() is called as the try logs in', async () => {
      let called = 0;
      const connection = new Connection({
        host: HOST,
        reconnect: () => {
          called++;
          return 0;
        },
      });
      let reconnected = false;
      connection.on('reconnect', () => (reconnected = true));
      await connection.connect();
      await connection.listen('orders', () => undefined);
      // The internals report the login before connect() resolves, which
      // is the last moment a close() can come before the try goes on.
      (connection as any)._intlCon.once('ready', () => connection.close());
      gateway.sockets[0].drop(1006);
      while (gateway.sockets[1]?.readyState !== 3) await tick(1);
      await tick();
      expect(called).toStrictEqual(1);
      expect(reconnected).toStrictEqual(false);
      expect(gateway.sockets[1].listens).toStrictEqual([]);
      expect(connection.state).toStrictEqual(ConnectionState.CLOSED);
    });

    it('should stop when close() is called while it listens again', async () => {
      let called = 0;
      const connection = new Connection({
        host: HOST,
        reconnect: () => {
          called++;
          return 0;
        },
      });
      let reconnected = false;
      connection.on('reconnect', () => (reconnected = true));
      await connection.connect();
      await connection.listen('orders', () => undefined);
      gateway.holdSql = 'LISTEN';
      gateway.sockets[0].drop(1006);
      while (!gateway.sockets[1]?.listens.length) await tick(1);
      await connection.close();
      await tick();
      expect(called).toStrictEqual(1);
      expect(reconnected).toStrictEqual(false);
      expect(gateway.sockets).toHaveLength(2);
    });

    it('should close once when close() is called twice', async () => {
      const connection = new Connection(HOST);
      await connection.connect();
      await Promise.all([connection.close(), connection.close()]);
      expect(connection.state).toStrictEqual(ConnectionState.CLOSED);
      expect(gateway.sockets[0].closedWith).toStrictEqual(1000);
    });

    it('should leave the connection closed when the hook returns false or throws', async () => {
      for (const hook of [
        () => false as const,
        () => {
          throw new Error('broken hook');
        },
      ]) {
        gateway.reset();
        const connection = new Connection({ host: HOST, reconnect: hook });
        await connection.connect();
        gateway.sockets[0].drop(1006);
        await tick();
        expect(gateway.sockets.length).toStrictEqual(1);
        expect(connection.state).toStrictEqual(ConnectionState.CLOSED);
      }
    });

    it('should stop waiting when close() is called', async () => {
      let called = 0;
      const connection = new Connection({
        host: HOST,
        reconnect: () => {
          called++;
          return 60_000;
        },
      });
      await connection.connect();
      gateway.sockets[0].drop(1006);
      await tick();
      expect(called).toStrictEqual(1);
      await connection.close();
      await tick();
      expect(gateway.sockets.length).toStrictEqual(1);
    });

    it('should not take a connect() that failed for a loss', async () => {
      let called = 0;
      const connection = new Connection({
        host: HOST,
        reconnect: () => {
          called++;
          return 0;
        },
      });
      gateway.loginError = true;
      await expect(connection.connect()).rejects.toThrow('does not exist');
      await tick();
      expect(called).toStrictEqual(0);
    });

    it("should not reconnect after the connection's own close()", async () => {
      let called = 0;
      const connection = new Connection({
        host: HOST,
        reconnect: () => {
          called++;
          return 0;
        },
      });
      await connection.connect();
      await connection.close();
      await tick();
      expect(called).toStrictEqual(0);
    });

    it("should be used by a pool's listen() connection", async () => {
      const calls: ReconnectContext[] = [];
      const pool = new Pool({
        host: HOST,
        reconnect: context => {
          calls.push(context);
          return 0;
        },
      });
      try {
        await pool.listen('orders', () => undefined);
        const reconnected = once(pool, 'reconnect');
        gateway.sockets[0].drop(1006);
        expect(await reconnected).toStrictEqual([{ attempt: 1 }]);
        expect(calls).toHaveLength(1);
        expect(gateway.sockets[1].listens).toStrictEqual(['LISTEN "orders"']);
      } finally {
        await pool.close(0);
      }
    });
  });
});
