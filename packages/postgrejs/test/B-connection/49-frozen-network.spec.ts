import {
  type AddressInfo,
  connect,
  createServer,
  type Server,
  type Socket,
} from 'node:net';
import { expect } from 'expect';
import { Connection, Pool } from 'postgrejs';

/**
 * A network that drops everything without closing the connection: a proxy
 * that stops passing data on and tells neither side.
 */
describe('frozen network', () => {
  let proxy: Server;
  let port: number;
  let frozen = false;
  /** Leaves the client's data unread as well, so its writes back up. */
  let unread = false;
  const sockets = new Set<Socket>();

  before(async () => {
    proxy = createServer(near => {
      const far = connect(
        Number(process.env.PGPORT) || 5432,
        process.env.PGHOST || '127.0.0.1',
      );
      near.on('data', d => {
        if (unread) near.pause();
        if (!frozen) far.write(d);
      });
      far.on('data', d => frozen || near.write(d));
      for (const s of [near, far]) {
        sockets.add(s);
        s.on('error', () => undefined);
        s.on('close', () => {
          sockets.delete(s);
          near.destroy();
          far.destroy();
        });
      }
    });
    await new Promise<void>(resolve => {
      proxy.listen(0, '127.0.0.1', resolve);
    });
    port = (proxy.address() as AddressInfo).port;
  });
  beforeEach(() => {
    frozen = false;
    unread = false;
  });
  afterEach(() => {
    for (const s of sockets) s.destroy();
  });
  after(() => {
    proxy.close();
  });

  const options = () => ({ host: '127.0.0.1', port });

  /** Fails the test well before mocha would, naming what is still waiting. */
  const within = <T>(promise: Promise<T>, ms = 3000): Promise<T> => {
    let timer: ReturnType<typeof setTimeout>;
    return Promise.race([
      promise,
      new Promise<never>((_, reject) => {
        timer = setTimeout(
          () => reject(new Error(`still pending after ${ms} ms`)),
          ms,
        );
      }),
    ]).finally(() => clearTimeout(timer));
  };

  describe('close()', () => {
    it('should not wait for a query running in a transaction', async () => {
      const connection = new Connection(options());
      await connection.connect();
      await connection.startTransaction();
      frozen = true;
      const query = connection.query('select 1');
      const failed = expect(query).rejects.toThrow('Connection closed');
      const start = Date.now();
      await within(connection.close(0));
      expect(Date.now() - start).toBeLessThan(500);
      await within(failed);
    });

    it('should not wait for good on the rollback of an idle transaction', async () => {
      const connection = new Connection(options());
      await connection.connect();
      await connection.startTransaction();
      frozen = true;
      await within(connection.close(0));
    });

    it('should not wait for data that cannot be written', async () => {
      const connection = new Connection(options());
      await connection.connect();
      frozen = true;
      unread = true;
      const query = connection.query('select length($1)', {
        params: ['x'.repeat(50_000_000)],
      });
      query.catch(() => undefined);
      await within(connection.close(0));
      await expect(query).rejects.toThrow('Connection closed');
    });

    it('should cost a pool the connection and free its place', async () => {
      const pool = new Pool({ ...options(), max: 1 });
      try {
        const connection = await pool.acquire();
        await connection.startTransaction();
        frozen = true;
        await within(connection.close());
        expect(pool.totalConnections).toStrictEqual(0);
        frozen = false;
        expect((await within(pool.query('select 1'))).rows).toStrictEqual([
          [1],
        ]);
      } finally {
        await within(pool.close(0));
      }
    });

    it('should cost a pool the connection with a query still running', async () => {
      const pool = new Pool({ ...options(), max: 1 });
      try {
        const connection = await pool.acquire();
        await connection.startTransaction();
        frozen = true;
        connection.query('select 1').catch(() => undefined);
        await within(connection.close(0));
        expect(pool.totalConnections).toStrictEqual(0);
      } finally {
        await within(pool.close(0));
      }
    });

    it('should not hold a pooled call on the rollback of what it left open', async () => {
      const pool = new Pool({ ...options(), max: 1 });
      try {
        const { cursor } = await pool.query('select 1', {
          cursor: true,
          autoCommit: false,
        });
        const destroyed = new Promise(resolve => {
          pool.once('destroy', resolve);
        });
        await cursor!.next();
        // Closed on the server, and only the rollback left to do
        const intlCon = (cursor as any)._statement.connection._intlCon;
        const rollback = intlCon.rollback;
        intlCon.rollback = function () {
          frozen = true;
          return rollback.call(this);
        };
        await cursor!.close();
        await within(destroyed);
        expect(pool.totalConnections).toStrictEqual(0);
      } finally {
        await within(pool.close(0));
      }
    });
  });

  describe('connect()', () => {
    it('should time out when the login gets no answer', async () => {
      frozen = true;
      const connection = new Connection({
        ...options(),
        connectTimeoutMs: 300,
      });
      await expect(within(connection.connect())).rejects.toThrow(
        'Connection timed out',
      );
    });

    it('should time out when the TLS request gets no answer', async () => {
      frozen = true;
      const connection = new Connection({
        ...options(),
        requireSSL: true,
        connectTimeoutMs: 300,
      });
      await expect(within(connection.connect())).rejects.toThrow(
        'Connection timed out',
      );
    });

    it('should move on to the next host', async () => {
      const silent = createServer(s => sockets.add(s));
      await new Promise<void>(resolve => {
        silent.listen(0, '127.0.0.1', resolve);
      });
      const connection = new Connection({
        hosts: [
          { host: '127.0.0.1', port: (silent.address() as AddressInfo).port },
          options(),
        ],
        connectTimeoutMs: 1000,
      });
      try {
        await within(connection.connect());
        expect((await connection.query('select 1')).rows).toStrictEqual([[1]]);
      } finally {
        await connection.close(0);
        silent.close();
      }
    });

    it('should leave an established connection alone', async () => {
      const connection = new Connection({
        ...options(),
        connectTimeoutMs: 500,
      });
      await connection.connect();
      try {
        await new Promise(resolve => {
          setTimeout(resolve, 700);
        });
        expect((await connection.query('select 1')).rows).toStrictEqual([[1]]);
      } finally {
        await connection.close(0);
      }
    });
  });
});
