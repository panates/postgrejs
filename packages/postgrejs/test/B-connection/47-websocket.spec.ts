import { expect } from 'expect';
import { Connection, ConnectionLostError, DataTypeOIDs, Pool } from 'postgrejs';
import {
  ACCESS_ROLE,
  startWsRelay,
  type WsRelay,
} from '../_support/ws-relay.js';

/**
 * A `ws://` host against a real server, through the simplest
 * relay there is: one TCP connection per WebSocket, bytes copied
 * unchanged. Every message of the protocol crosses the WebSocket here,
 * so these are the same checks a browser would need to pass.
 */
describe('Connecting through a WebSocket relay', function () {
  let relay: WsRelay;
  let connection: Connection;
  /* A port where nothing listens beside the relay's address: a
     connection that dialled host and port over TCP instead would be
     refused at once, so every test here fails unless it really went
     through the WebSocket. Under `test:gateway:access` it logs in with
     the access token and no user. */
  const viaRelay = () => ({
    host: relay.url,
    port: 1,
    ...(relay.accessToken ? { accessToken: relay.accessToken } : undefined),
  });

  before(async function () {
    // Node 22 has a global WebSocket; Bun has one too.
    if (!(globalThis as any).WebSocket) return this.skip();
    relay = await startWsRelay();
  });

  after(async () => {
    await relay?.close();
  });

  afterEach(async () => {
    if (connection) await connection.close(0);
  });

  it('should connect and run a query, without dialing host or port', async () => {
    const sessionsBefore = relay.sessions;
    connection = new Connection(viaRelay());
    await connection.connect();
    const r = await connection.query('select 1 as one, current_user as u');
    expect(r.rows?.[0][0]).toStrictEqual(1);
    expect(relay.sessions).toStrictEqual(sessionsBefore + 1);
  });

  it('should round-trip binary values over the extended protocol', async () => {
    connection = new Connection(viaRelay());
    await connection.connect();
    const r = await connection.query(
      'select $1::int4 as i, $2::float8 as f, $3::text as t, $4::bytea as b, $5::int4[] as a, $6::jsonb as j',
      {
        params: [
          42,
          3.5,
          'çğüşöı 🐘',
          Buffer.from([1, 2, 255]),
          [1, 2, 3],
          { a: [1, 'x'] },
        ],
        objectRows: true,
      },
    );
    const row = r.rows![0];
    expect(row.i).toStrictEqual(42);
    expect(row.f).toStrictEqual(3.5);
    expect(row.t).toStrictEqual('çğüşöı 🐘');
    expect(Array.from(row.b as Buffer)).toStrictEqual([1, 2, 255]);
    expect(row.a).toStrictEqual([1, 2, 3]);
    expect(row.j).toStrictEqual({ a: [1, 'x'] });
  });

  it('should carry many rows, a prepared statement and a cursor', async () => {
    connection = new Connection(viaRelay());
    await connection.connect();
    const big = await connection.query(
      'select g, md5(g::text) from generate_series(1, 5000) g',
    );
    expect(big.rows!.length).toStrictEqual(5000);

    await connection.startTransaction();
    await connection.execute('create temp table ws_t (id int primary key)');
    const st = await connection.prepare('insert into ws_t values ($1)', {
      paramTypes: [DataTypeOIDs.int4],
    });
    for (let i = 1; i <= 20; i++) await st.execute({ params: [i] });
    await st.close();
    const cursorResult = await connection.query('select id from ws_t', {
      cursor: true,
      fetchCount: 7,
    });
    let n = 0;
    while (await cursorResult.cursor!.next()) n++;
    await cursorResult.cursor!.close();
    await connection.rollback();
    expect(n).toStrictEqual(20);
  });

  it('should surface a server error and stay usable', async () => {
    connection = new Connection(viaRelay());
    await connection.connect();
    await expect(
      connection.query('select * from no_such_table_ws'),
    ).rejects.toThrow(/does not exist/);
    const r = await connection.query('select 2');
    expect(r.rows?.[0][0]).toStrictEqual(2);
  });

  it('should send a cancel request through the relay too', async () => {
    connection = new Connection(viaRelay());
    await connection.connect();
    const sessionsBefore = relay.sessions;
    const running = connection.query('select pg_sleep(5)');
    await new Promise(resolve => setTimeout(resolve, 200));
    await connection.cancel();
    await expect(running).rejects.toThrow(/cancel/i);
    // The cancel request is a session of its own.
    expect(relay.sessions).toStrictEqual(sessionsBefore + 1);
  });

  it('should deliver LISTEN/NOTIFY', async () => {
    connection = new Connection(viaRelay());
    await connection.connect();
    const payload = new Promise<string>(resolve =>
      connection.listen('ws_channel', msg => resolve(msg.payload!)),
    );
    await connection.query(
      "select pg_notify('ws_channel', 'over a WebSocket')",
    );
    expect(await payload).toStrictEqual('over a WebSocket');
  });

  it('should pool connections through the relay', async () => {
    const pool = new Pool({ ...viaRelay(), max: 3 });
    try {
      const results = await Promise.all(
        [1, 2, 3, 4, 5].map(i => pool.query(`select ${i}`)),
      );
      expect(results.map(r => r.rows?.[0][0])).toStrictEqual([1, 2, 3, 4, 5]);
    } finally {
      await pool.close(0);
    }
  });

  it('should fail cleanly when nothing answers at the address', async () => {
    connection = new Connection({
      host: 'ws://127.0.0.1:9',
      connectTimeoutMs: 2000,
    });
    await expect(connection.connect()).rejects.toThrow(/WebSocket/);
  });

  describe('postgrejs-gateway sessions', () => {
    /** The session each login landed in, in order, from the gateway's log. */
    const sessions = () =>
      relay.log
        .map(line =>
          / logged in as \S+ to \S+(?: with an access token)?, session (\S+)$/.exec(
            line,
          ),
        )
        .filter(m => m)
        .map(m => m![1]);

    /**
     * Checks how the logins that joined a session reached the server: through
     * the token route under `test:gateway:token`, with the password otherwise,
     * and never through the token route first and the password after it.
     */
    const expectJoinedWithToken = (joined: number) => {
      const withToken = relay.log.filter(line => / with its token$/.test(line));
      expect(withToken.length).toStrictEqual(
        process.env.PGGATEWAY_TOKEN_LOGINS ? joined : 0,
      );
      expect(
        relay.log.filter(line => / logs in with its password: /.test(line)),
      ).toStrictEqual([]);
    };

    beforeEach(function () {
      // The Node relay has no sessions and hands out no token.
      if (!relay.gateway) this.skip();
      relay.log.length = 0;
    });

    it('should log in with the access token as its role', async function () {
      if (!relay.accessToken) this.skip();
      connection = new Connection(viaRelay());
      await connection.connect();
      const r = await connection.query('select current_user');
      expect(r.rows?.[0][0]).toStrictEqual(ACCESS_ROLE);
      expect(
        relay.log.filter(
          line =>
            line.includes(` logged in as ${ACCESS_ROLE} to `) &&
            line.includes(' with an access token, session '),
        ).length,
      ).toStrictEqual(1);
    });

    it('should put the connections of a pool in one session', async () => {
      const pool = new Pool({ ...viaRelay(), max: 2 });
      try {
        const first = await pool.acquire();
        const second = await pool.acquire();
        expect(pool.config.gatewayTokenStore!.get()).toMatch(/^[\w-]+\./);
        await first.close();
        await second.close();
        const [a, b] = sessions();
        expect(b).toStrictEqual(a);
        expectJoinedWithToken(1);
      } finally {
        await pool.close(0);
      }
    });

    it('should end the session for every connection on logout', async () => {
      connection = new Connection(viaRelay());
      await connection.connect();
      const other = new Connection({
        ...viaRelay(),
        gatewayTokenStore: connection.config.gatewayTokenStore,
      });
      await other.connect();
      const [a, b] = sessions();
      expect(b).toStrictEqual(a);
      expectJoinedWithToken(1);
      const closed = new Promise<any>(resolve => other.once('close', resolve));
      await connection.close({ logout: true });
      const reason = await closed;
      expect(reason).toBeInstanceOf(ConnectionLostError);
      expect(reason.sessionEnded).toStrictEqual(true);
      expect(other.config.gatewayTokenStore!.get()).toBeUndefined();
    });

    it('should reconnect into the same session', async () => {
      connection = new Connection({ ...viaRelay(), reconnect: () => 0 });
      await connection.connect();
      const killer = new Connection();
      await killer.connect();
      try {
        const reconnected = new Promise(resolve =>
          connection.once('reconnect', resolve),
        );
        await killer.query(
          `select pg_terminate_backend(${connection.processID})`,
        );
        expect(await reconnected).toStrictEqual({ attempt: 1 });
      } finally {
        await killer.close(0);
      }
      const r = await connection.query('select 1');
      expect(r.rows?.[0][0]).toStrictEqual(1);
      const [a, b] = sessions();
      expect(b).toStrictEqual(a);
      expectJoinedWithToken(1);
    });
  });
});
