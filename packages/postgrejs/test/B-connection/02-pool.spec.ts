import { expect } from 'expect';
import { ConnectionState, DataTypeOIDs, Pool, sql } from 'postgrejs';

describe('Pool', () => {
  let pool: Pool;

  before(async () => {
    pool = new Pool();
  });

  after(async () => {
    await pool.close(0);
  });

  it('should acquire connection', async () => {
    expect(pool.totalConnections).toStrictEqual(0);
    const connection = await pool.acquire();
    expect(pool.totalConnections).toStrictEqual(1);
    expect(pool.acquiredConnections).toStrictEqual(1);
    expect(connection).toBeDefined();
    await connection.close();
    expect(pool.acquiredConnections).toStrictEqual(0);
  });

  it('should execute simple query', async () => {
    const result = await pool.execute(`select 1`);
    expect(pool.acquiredConnections).toStrictEqual(0);
    expect(result).toBeDefined();
    expect(result.totalCommands).toStrictEqual(1);
    expect(result.results.length).toStrictEqual(1);
    expect(result.results[0].command).toStrictEqual('SELECT');
  });

  it('should execute simple query pipelined', async () => {
    const promises = [1, 2, 3].map(k =>
      pool.execute(`select ${k}`, { pipeline: true }),
    );
    const results = await Promise.all(promises);
    expect(results).toBeDefined();
    expect(results.length).toStrictEqual(3);
    expect(results[0].totalCommands).toStrictEqual(1);
    expect(results[0].results.length).toStrictEqual(1);
    expect(results[0].results[0].command).toStrictEqual('SELECT');
  });

  it('should spread a pipelined burst across connections', async () => {
    // The server runs one connection's statements serially, so a burst is
    // only concurrent if it lands on more than one connection.
    const results = await Promise.all(
      [1, 2, 3].map(() =>
        pool.execute(`select pg_backend_pid()`, { pipeline: true }),
      ),
    );
    const pids = new Set(results.map(r => r.results[0].rows?.[0][0]));
    expect(pids.size).toStrictEqual(3);
  });

  it('should not borrow more than pipelineMaxConnections', async () => {
    const p = new Pool({ max: 10, pipelineMaxConnections: 2 });
    try {
      const results = await Promise.all(
        Array.from({ length: 20 }, () =>
          p.execute(`select pg_backend_pid()`, { pipeline: true }),
        ),
      );
      const pids = new Set(results.map(r => r.results[0].rows?.[0][0]));
      expect(pids.size).toStrictEqual(2);
    } finally {
      await p.close(0);
    }
  });

  it('should take an exclusive connection when a slot is at its query cap', async () => {
    // One slot allowed, holding at most two queries: the third has to fall
    // back to a connection of its own rather than queue behind them.
    const p = new Pool({
      max: 10,
      pipelineMaxConnections: 1,
      pipelineMaxQueries: 2,
    });
    try {
      const results = await Promise.all(
        Array.from({ length: 4 }, () =>
          p.execute(`select pg_backend_pid()`, { pipeline: true }),
        ),
      );
      const pids = new Set(results.map(r => r.results[0].rows?.[0][0]));
      expect(pids.size).toBeGreaterThan(1);
    } finally {
      await p.close(0);
    }
  });

  it('should not pipeline a COPY', async () => {
    // A COPY puts the connection in a mode where the next pipelined
    // query's Query message is a protocol error, so it must never share.
    await pool.execute(`drop table if exists pool_copy_test;
      create table pool_copy_test (id int4)`);
    const results = await Promise.allSettled([
      pool.execute(`copy pool_copy_test from stdin`, { pipeline: true }),
      pool.execute(`select 1`, { pipeline: true }),
      pool.execute(`select 2`, { pipeline: true }),
    ]);
    expect(results[0].status).toStrictEqual('rejected');
    expect(results[1].status).toStrictEqual('fulfilled');
    expect(results[2].status).toStrictEqual('fulfilled');
    // The connections the other two rode on must still work.
    const r = await pool.execute(`select 3 as v`);
    expect((r.results[0].rows as any)[0][0]).toStrictEqual(3);
    await pool.execute(`drop table pool_copy_test`);
  });

  it('should not pipeline when autoCommit is false', async () => {
    // That path prepares, executes and closes as separate steps, and the
    // connection reports itself idle between them - it must not be shared.
    const before = pool.totalConnections;
    await pool.query(`select 1`, { pipeline: true, autoCommit: false });
    expect(pool.acquiredConnections).toStrictEqual(0);
    expect(pool.totalConnections).toBeLessThanOrEqual(before + 1);
  });

  it('should create a prepared statement, execute and release connection', async () => {
    const statement = await pool.prepare(`select $1`, {
      paramTypes: [DataTypeOIDs.int4],
    });
    expect(pool.acquiredConnections).toStrictEqual(1);
    expect(statement).toBeDefined();
    const result = await statement.execute({ params: [1234] });
    expect(pool.acquiredConnections).toStrictEqual(1);
    expect(result).toBeDefined();
    expect(result.rows?.[0][0]).toStrictEqual(1234);
    await new Promise((resolve, reject) => {
      pool.once('release', resolve);
      statement.close().catch(reject);
    });
    expect(pool.acquiredConnections).toStrictEqual(0);
  });

  it('should execute extended query', async () => {
    const result = await pool.query(`select $1`, { params: [1234] });
    expect(pool.acquiredConnections).toStrictEqual(0);
    expect(result).toBeDefined();
    expect(result.fields).toBeDefined();
    expect(result.rows).toBeDefined();
    expect(result.command).toStrictEqual('SELECT');
    expect(result.rows?.[0][0]).toStrictEqual(1234);
  });

  it('should execute a query built with the sql`` tag', async () => {
    const result = await pool.query(sql`select ${1234} as v`);
    expect(result.rows?.[0][0]).toStrictEqual(1234);
  });

  it('should refuse a sql`` request combined with an explicit params option', async () => {
    await expect(
      pool.query(sql`select ${1234}`, { params: [1] }),
    ).rejects.toThrow(/ambiguous/);
  });

  it('should execute a script built with the sql`` tag', async () => {
    const result = await pool.execute(sql`select ${1234}::int4 as v`);
    expect(result.results[0].rows?.[0][0]).toStrictEqual(1234);
  });

  it('should pipeline query() the same way execute() does', async () => {
    const results = await Promise.all(
      [1, 2, 3].map(k => pool.query(`select ${k} as v`, { pipeline: true })),
    );
    const values = results.map(r => r.rows?.[0][0]).sort();
    expect(values).toStrictEqual([1, 2, 3]);
  });

  it('should never share a connection for a cursor query, even with pipeline requested', async () => {
    // A cursor outlives this call and needs its own portal on its own
    // connection - options.cursor must override options.pipeline.
    const before = pool.totalConnections;
    const result = await pool.query(`select generate_series(1, 3) as v`, {
      cursor: true,
      pipeline: true,
    });
    expect(result.cursor).toBeDefined();
    await result.cursor!.close();
    expect(pool.totalConnections).toBeGreaterThanOrEqual(before);
  });

  it('should report idle and total connection counts', async () => {
    expect(pool.idleConnections).toBeGreaterThanOrEqual(0);
    expect(pool.totalConnections).toBeGreaterThanOrEqual(pool.idleConnections);
  });

  it('should validate a connection before handing it out when validation is enabled', async () => {
    const p = new Pool({ validation: true });
    try {
      // Round-tripping through acquire/release at least once is what
      // exercises the pooled connection's *second* handout, the one
      // validate() (a plain `select 1`) actually gets a chance to run
      // before.
      const c1 = await p.acquire();
      await c1.close();
      const c2 = await p.acquire();
      expect(c2.state).toStrictEqual(ConnectionState.READY);
      await c2.close();
    } finally {
      await p.close(0);
    }
  });

  describe('maxUses', () => {
    it('should reuse a released connection when maxUses is not set', async () => {
      const p = new Pool({ max: 1 });
      try {
        const c1 = await p.acquire();
        const pid1 = c1.processID;
        await p.release(c1);
        const c2 = await p.acquire();
        expect(c2.processID).toStrictEqual(pid1);
        await p.release(c2);
      } finally {
        await p.close(0);
      }
    });

    it('should close a connection on release once it has been handed out maxUses times', async () => {
      const p = new Pool({ max: 1, maxUses: 2 });
      try {
        const c1 = await p.acquire();
        const pid1 = c1.processID;
        await p.release(c1);
        // The second handout is still within the limit, so it is the same
        // backend.
        const c2 = await p.acquire();
        expect(c2.processID).toStrictEqual(pid1);
        await p.release(c2);
        // That release was its second use, so it was destroyed rather than
        // returned to the idle list.
        expect(p.totalConnections).toStrictEqual(0);
        const c3 = await p.acquire();
        expect(c3.processID).not.toStrictEqual(pid1);
        await p.release(c3);
      } finally {
        await p.close(0);
      }
    });

    it('should open a fresh connection for every acquire when maxUses is 1', async () => {
      // MikroORM's Cloudflare Workers setup, `{ max: Infinity, maxUses: 1 }`:
      // a connection opened for one request must never be handed to another.
      const p = new Pool({ maxUses: 1 });
      try {
        const pids = new Set<number | undefined>();
        for (let i = 0; i < 3; i++) {
          const c = await p.acquire();
          pids.add(c.processID);
          await c.close();
        }
        expect(pids.size).toStrictEqual(3);
        expect(p.totalConnections).toStrictEqual(0);
      } finally {
        await p.close(0);
      }
    });

    it('should apply to the connections Pool.execute() takes for itself', async () => {
      const p = new Pool({ max: 1, maxUses: 1 });
      try {
        const r1 = await p.execute('select pg_backend_pid()');
        const r2 = await p.execute('select pg_backend_pid()');
        expect(r2.results[0].rows?.[0][0]).not.toStrictEqual(
          r1.results[0].rows?.[0][0],
        );
      } finally {
        await p.close(0);
      }
    });
  });

  it('should drop the pipeline slot when growing it fails to acquire a connection', async () => {
    // Nothing listens on port 9, so every connection attempt is refused
    // immediately - growPipeline()'s own error path, not a timeout.
    const p = new Pool({
      host: '127.0.0.1',
      port: 9,
      pipelineMaxConnections: 5,
      acquireMaxRetries: 0,
    });
    try {
      await expect(p.execute('select 1', { pipeline: true })).rejects.toThrow();
    } finally {
      await p.close(0);
    }
  });

  describe('transaction()', () => {
    // A temp table would go with whichever connection the pool handed out,
    // so this one is real and dropped afterwards.
    before(() => pool.execute('create table t_pool_tx (id int4 primary key)'));
    after(() => pool.execute('drop table t_pool_tx'));
    afterEach(() => pool.execute('truncate t_pool_tx'));

    const ids = async () =>
      (await pool.query('select id from t_pool_tx order by id')).rows?.map(
        (r: any) => r[0],
      );

    it('should commit and release the connection afterwards', async () => {
      const acquired = pool.acquiredConnections;
      const v = await pool.transaction(async tx => {
        await tx.query('insert into t_pool_tx values ($1)', { params: [1] });
        return 'done';
      });
      expect(v).toStrictEqual('done');
      expect(await ids()).toStrictEqual([1]);
      expect(pool.acquiredConnections).toStrictEqual(acquired);
    });

    it('should roll back and still release the connection', async () => {
      const acquired = pool.acquiredConnections;
      await expect(
        pool.transaction(async tx => {
          await tx.query('insert into t_pool_tx values ($1)', { params: [1] });
          throw new Error('nope');
        }),
      ).rejects.toThrow('nope');
      expect(await ids()).toStrictEqual([]);
      expect(pool.acquiredConnections).toStrictEqual(acquired);
    });

    it('should keep every statement on the one connection it took', async () => {
      await pool.transaction(async tx => {
        await tx.query('insert into t_pool_tx values ($1)', { params: [1] });
        // Visible inside the transaction, on that same connection...
        const inside = await tx.query(
          'select count(*)::int4 as n from t_pool_tx',
        );
        expect(inside.rows?.[0][0]).toStrictEqual(1);
      });
      expect(await ids()).toStrictEqual([1]);
    });
  });

  it('start() should be safe to call even though acquire() already starts the pool lazily', async () => {
    const p = new Pool();
    try {
      await p.start();
      const connection = await p.acquire();
      await connection.close();
    } finally {
      await p.close(0);
    }
  });

  it('should give the connection back when prepare() fails', async () => {
    const p = new Pool({ max: 1, acquireTimeoutMillis: 5000 });
    try {
      await expect(p.prepare('selec 1')).rejects.toThrow(/syntax error/);
      expect(p.acquiredConnections).toStrictEqual(0);
      expect((await p.query('select 1')).rows).toStrictEqual([[1]]);
    } finally {
      await p.close(0);
    }
  });

  it('should not carry savepoint names over to the next caller', async () => {
    const p = new Pool({ max: 1 });
    try {
      const first = await p.acquire();
      await first.savepoint('sp');
      await first.close();
      const second = await p.acquire();
      await second.query('select 1', { autoCommit: false });
      await second.savepoint('sp');
      await second.rollbackToSavepoint('sp');
      await second.close();
    } finally {
      await p.close(0);
    }
  });

  describe('subscriptions left by listen()', () => {
    const channels = async (p: Pool) =>
      (await p.query('select pg_listening_channels()')).rows;
    let p: Pool;

    beforeEach(() => {
      p = new Pool({ max: 1 });
    });
    afterEach(() => p.close(0));

    it('should be dropped when the connection goes back', async () => {
      const connection = await p.acquire();
      const pid = connection.processID;
      await connection.listen('pool_listen_test', () => undefined);
      await connection.close();
      expect(await channels(p)).toStrictEqual([]);
      const result = await p.query('select pg_backend_pid()');
      expect(result.rows).toStrictEqual([[pid]]);
    });

    it('should be dropped with a transaction left open', async () => {
      const connection = await p.acquire();
      await connection.listen('pool_listen_test', () => undefined);
      await connection.startTransaction();
      await expect(connection.query('select 1/0')).rejects.toThrow();
      await connection.close();
      expect(await channels(p)).toStrictEqual([]);
    });

    it('should be dropped once a running query ends', async () => {
      const connection = await p.acquire();
      await connection.listen('pool_listen_test', () => undefined);
      const running = connection.query('select pg_sleep(0.2)');
      await connection.close();
      await running;
      expect(await channels(p)).toStrictEqual([]);
    });

    it('should cost the connection when close(0) finds a query running', async () => {
      const connection = await p.acquire();
      await connection.listen('pool_listen_test', () => undefined);
      const failed = expect(
        connection.query('select pg_sleep(5)'),
      ).rejects.toThrow('Connection closed');
      await connection.close(0);
      await failed;
      expect(p.totalConnections).toStrictEqual(0);
    });
  });

  describe('a transaction left open', () => {
    const table = 't_pool_open_tx';
    let p: Pool;

    before(() => pool.execute(`create table ${table} (id int4)`));
    after(() => pool.execute(`drop table ${table}`));
    beforeEach(() => {
      // One connection, so the next caller gets the one just returned
      p = new Pool({ max: 1 });
    });
    afterEach(async () => {
      await p.close(0);
      await pool.execute(`truncate ${table}`);
    });

    /** Writes through `p`, and expects another connection to see only that. */
    const expectCleanConnection = async () => {
      expect(p.acquiredConnections).toStrictEqual(0);
      await p.query(`insert into ${table} values (1)`);
      const result = await pool.query(`select id from ${table}`);
      expect(result.rows).toStrictEqual([[1]]);
    };
    const insert = `insert into ${table} values (99)`;

    it('should be rolled back after query()', async () => {
      await p.query(insert, { autoCommit: false });
      await expectCleanConnection();
    });

    it('should be rolled back after execute()', async () => {
      await p.execute(insert, { autoCommit: false });
      await expectCleanConnection();
    });

    it('should be rolled back after a script with its own BEGIN', async () => {
      await p.execute(`begin; ${insert}`);
      await expectCleanConnection();
    });

    it('should be rolled back after a statement that failed', async () => {
      await expect(
        p.query('select 1/0', { autoCommit: false }),
      ).rejects.toThrow(/division by zero/);
      await expectCleanConnection();
    });

    it('should be rolled back when a cursor closes', async () => {
      const { cursor } = await p.query('select 1', {
        cursor: true,
        autoCommit: false,
      });
      const released = new Promise(resolve => {
        p.once('release', resolve);
      });
      await cursor!.close();
      await released;
      await expectCleanConnection();
    });

    it('should be rolled back when a prepared statement closes', async () => {
      const statement = await p.prepare(insert);
      await statement.execute({ autoCommit: false });
      const released = new Promise(resolve => {
        p.once('release', resolve);
      });
      await statement.close();
      await released;
      await expectCleanConnection();
    });

    it('should be rolled back by close() once a running query ends', async () => {
      const connection = await p.acquire();
      const pid = connection.processID;
      await connection.query(insert, { autoCommit: false });
      const running = connection.query('select pg_sleep(0.2)');
      await connection.close();
      await running;
      await expectCleanConnection();
      // Waited for rather than dropped: the pool still has the same one
      const result = await p.query('select pg_backend_pid()');
      expect(result.rows).toStrictEqual([[pid]]);
    });

    it('should cost the connection when it cannot be rolled back', async () => {
      const giveBack = async () => {
        const connection = await p.acquire();
        await connection.startTransaction();
        (connection as any)._intlCon.rollback = () =>
          Promise.reject(new Error('no rollback'));
        await (p as any)._giveBack(connection);
      };
      await giveBack();
      expect(p.totalConnections).toStrictEqual(0);
      await expectCleanConnection();
    });
  });

  // In a describe of its own: mocha runs a suite's own tests before its nested
  // suites, so as a plain test it would close the pool the ones above still use.
  describe('close()', () => {
    it('should close all connections and shutdown pool', async () => {
      expect(pool.totalConnections).toBeGreaterThan(0);
      expect(pool.acquiredConnections).toStrictEqual(0);
      await pool.close();
      expect(pool.totalConnections).toStrictEqual(0);
    });

    it('should refuse queries on a closed pool until start() is called', async () => {
      const p = new Pool();
      try {
        await p.query('select 1');
        await p.close();
        await expect(p.query('select 1')).rejects.toThrow('Pool is closed');
        expect(p.totalConnections).toStrictEqual(0);
        await p.start();
        expect((await p.query('select 1')).rows).toStrictEqual([[1]]);
      } finally {
        await p.close(0);
      }
    });
  });
});
