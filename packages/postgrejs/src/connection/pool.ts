import {
  Pool as LightningPool,
  type PoolConfiguration as LPoolConfiguration,
  type PoolFactory,
} from 'lightning-pool';
import { coerceToBoolean, coerceToInt } from 'putil-varhelpers';
import { ConnectionState } from '../constants.js';
import type { PoolConfiguration } from '../interfaces/database-connection-params.js';
import type { CloseOptions } from '../interfaces/gateway.js';
import type { PoolEvents } from '../interfaces/pool-events.js';
import type { QueryOptions } from '../interfaces/query-options.js';
import type { QueryResult } from '../interfaces/query-result.js';
import type { ScriptExecuteOptions } from '../interfaces/script-execute-options.js';
import type { ScriptResult } from '../interfaces/script-result.js';
import type { StatementPrepareOptions } from '../interfaces/statement-prepare-options.js';
import type { TransactionOptions } from '../interfaces/transaction-options.js';
import { SafeEventEmitter } from '../safe-event-emitter.js';
import {
  isTraced,
  type PoolAcquireTraceContext,
  poolChannels,
  tracingChannels,
} from '../tracing.js';
import { normalizeChannelName } from '../util/channel-name.js';
import { getConnectionConfig } from '../util/connection-config.js';
import { MemoryTokenStore } from '../util/memory-token-store.js';
import { QueryRequest } from '../util/sql-tag.js';
import { startsCopy, startsTransaction } from '../util/starts-transaction.js';
import { Connection, type NotificationCallback } from './connection.js';
import { getIntlConnection, IntlConnection } from './intl-connection.js';
import type { PreparedStatement } from './prepared-statement.js';

/**
 * @deprecated `pipeline` is part of `QueryOptions` and
 * `ScriptExecuteOptions` now, so every connection takes it too. Kept as
 * an alias of that one field so the exported type still means what it
 * did.
 */
export type PoolPipelineOptions = Pick<QueryOptions, 'pipeline'>;

/** What `Pool.query()` takes - a connection's own options, since it runs on one. */
export type PoolQueryOptions = QueryOptions;
/** What `Pool.execute()` takes, for the same reason. */
export type PoolScriptExecuteOptions = ScriptExecuteOptions;

/**
 * One pooled connection the pipelined path is currently borrowing.
 *
 * A slot joins the list the moment its acquire starts rather than when it
 * finishes, so callers arriving while a connection is still being opened
 * queue onto `promise` instead of starting a second acquire of their own.
 * `load` counts queries handed to this slot that have not settled yet - it
 * is incremented synchronously, at selection time, which `runningQueryCount`
 * cannot be: everything in a Promise.all() burst picks its connection before
 * any of them reaches execute(), so at that point every connection still
 * reports zero running queries.
 */
interface PipelineSlot {
  /** The connection once it is open. */
  connection?: Connection;
  /** What everything waiting for this slot awaits. */
  promise: Promise<Connection>;
  /** Queries handed to this slot that have not settled yet. */
  load: number;
}

/**
 * A set of database connections that are opened when needed, lent out and
 * taken back.
 *
 * Use a pool in a server, or anywhere queries run from several places at
 * once. `query()`, `execute()` and `transaction()` each take a connection,
 * use it and give it back, so most code never holds a connection itself.
 * Use `acquire()` only when several statements must run on the same
 * connection, such as around an advisory lock. A script or CLI tool that
 * runs one thing at a time can use a plain `Connection` instead.
 *
 * Things to know:
 *
 * - It takes the same configuration as a `Connection`, plus pool limits
 *   such as `min`, `max` and `idleTimeoutMillis`.
 * - Nothing connects until a connection is first needed. `start()` opens
 *   the `min` connections early.
 * - A connection taken with `acquire()` must be given back, with
 *   `connection.close()` or `pool.release()`.
 * - Its events and their arguments are listed in `PoolEvents`.
 *
 * @example
 * ```ts
 * import { Pool } from 'postgrejs';
 *
 * const pool = new Pool({ host: 'localhost', database: 'mydb', max: 10 });
 * const result = await pool.query('select id, name from customers where id = $1', {
 *   params: [1],
 * });
 * result.rows?.[0]; // [1, 'Acme']
 * await pool.close();
 * ```
 */
export class Pool extends SafeEventEmitter<PoolEvents> {
  protected readonly _pool: LightningPool<IntlConnection>;
  protected readonly _notificationListeners = new SafeEventEmitter();
  protected _notificationConnection?: Connection;
  protected readonly _pipelineSlots: PipelineSlot[] = [];
  protected _closePublished = false;
  /** Set by `close({ logout: true })`, read as each connection closes. */
  protected _loggingOut = false;
  /**
   * Why a connection is about to be destroyed, for the ones that were not
   * destroyed on purpose. lightning-pool's own 'destroy' carries the
   * resource and nothing else, so the reason is recorded on the way in -
   * when the connection reports its close - and read back out when the
   * pool reports the removal.
   */
  protected readonly _destroyReasons = new WeakMap<IntlConnection, Error>();
  protected _pipelineMaxQueries: number;
  protected _pipelineMaxConnections: number;
  /** What this pool was built with, frozen. */
  readonly config: PoolConfiguration;

  /**
   * Creates the pool. No connection is opened yet.
   *
   * @param config - How to reach the server and how many connections to
   * keep: an object, a connection string, or nothing to read it all from
   * the environment.
   */
  constructor(config?: PoolConfiguration | string) {
    super();
    const cfg = getConnectionConfig(config) as PoolConfiguration;
    // One store for every connection, so they all join one gateway session.
    cfg.gatewayTokenStore ||= new MemoryTokenStore();
    this.config = Object.freeze(cfg);
    /* Every lightning-pool option has to be copied here by name.
       PoolConfiguration extends lightning-pool's own type, so one left out
       still compiles and is then dropped without a word - maxUses, fifo
       and houseKeepInterval all were. test/A-common/pool-options.spec.ts
       fails when lightning-pool has an option this block does not pass. */
    const poolOptions: LPoolConfiguration = {};
    poolOptions.acquireMaxRetries = coerceToInt(cfg.acquireMaxRetries, 0);
    poolOptions.acquireRetryWait = coerceToInt(cfg.acquireRetryWait, 2000);
    poolOptions.acquireTimeoutMillis = coerceToInt(cfg.acquireTimeoutMillis, 0);
    poolOptions.fifo = coerceToBoolean(cfg.fifo, true);
    poolOptions.houseKeepInterval = coerceToInt(cfg.houseKeepInterval, 1000);
    poolOptions.idleTimeoutMillis = coerceToInt(cfg.idleTimeoutMillis, 30000);
    poolOptions.max = coerceToInt(cfg.max, 10);
    poolOptions.maxQueue = coerceToInt(cfg.maxQueue, 1000);
    poolOptions.maxUses = coerceToInt(cfg.maxUses, 0);
    poolOptions.min = coerceToInt(cfg.min, 0);
    poolOptions.minIdle = coerceToInt(cfg.minIdle, 0);
    poolOptions.validation = coerceToBoolean(cfg.validation, false);
    this._pipelineMaxQueries = Math.max(
      coerceToInt(cfg.pipelineMaxQueries, 100),
      1,
    );
    this._pipelineMaxConnections = Math.max(
      coerceToInt(cfg.pipelineMaxConnections, poolOptions.max),
      0,
    );
    const poolFactory: PoolFactory<IntlConnection> = {
      create: async () => {
        /* c8 ignore start */
        if (this.listenerCount('debug')) {
          this.emit('debug', {
            location: 'Pool.factory.create',
            pool: this,
            message: `new connection creating`,
          });
        }
        /* c8 ignore stop */
        const intlCon = new IntlConnection(cfg);
        await intlCon.connect(this);
        intlCon.on('close', (reason?: Error) =>
          this._onConnectionClosed(intlCon, reason),
        );
        /* c8 ignore start */
        if (this.listenerCount('debug')) {
          this.emit('debug', {
            location: 'Pool.factory.create',
            pool: this,
            message: `[${intlCon.processID}] connection created`,
          });
        }
        /* c8 ignore stop */
        return intlCon;
      },
      destroy: intlCon => {
        /* c8 ignore start */
        if (this.listenerCount('debug')) {
          this.emit('debug', {
            location: 'Pool.factory.destroy',
            pool: this,
            message: `[${intlCon.processID}] connection destroy`,
          });
        }
        /* c8 ignore stop */
        return intlCon.close(this._loggingOut);
      },
      reset: (intlCon: IntlConnection) => {
        /* c8 ignore start */
        if (this.listenerCount('debug')) {
          this.emit('debug', {
            location: 'Pool.factory.reset',
            pool: this,
            message: `[${intlCon.processID}] connection reset`,
          });
        }
        /* c8 ignore stop */
        intlCon.owner = undefined;
        intlCon.removeAllListeners();
        intlCon.once('close', (reason?: Error) =>
          this._onConnectionClosed(intlCon, reason),
        );
        (intlCon as any)._refCount = 0;
      },
      validate: async (intlCon: IntlConnection) => {
        /* c8 ignore start */
        if (this.listenerCount('debug')) {
          this.emit('debug', {
            location: 'Pool.factory.validate',
            pool: this,
            message: `[${intlCon.processID}] connection validate`,
          });
        }
        /* c8 ignore stop */
        if (intlCon.state !== ConnectionState.READY)
          throw new Error('Connection is not active');
        await intlCon.execute('select 1;');
      },
    };

    this._pool = new LightningPool<IntlConnection>(poolFactory, poolOptions);
    this._pool.on('return', (...args) => {
      if (poolChannels.checkin.hasSubscribers)
        poolChannels.checkin.publish({ pool: this, resource: args[0] });
      this.emit('release', ...args);
    });
    this._pool.on('error', (...args) => this.emit('error', ...args));
    this._pool.on('acquire', (...args) => {
      if (poolChannels.checkout.hasSubscribers)
        poolChannels.checkout.publish({ pool: this, resource: args[0] });
      this.emit('acquire', ...args);
    });
    this._pool.on('request-timeout', () => {
      if (poolChannels.timeout.hasSubscribers)
        poolChannels.timeout.publish({ pool: this });
    });
    this._pool.on('destroy', (intlCon: IntlConnection) =>
      this._onConnectionDestroyed(intlCon),
    );
    if (poolChannels.create.hasSubscribers)
      poolChannels.create.publish({ pool: this });
  }

  /** How many connections are lent out right now. */
  get acquiredConnections() {
    return this._pool.acquired;
  }

  /** How many open connections are idle in the pool. */
  get idleConnections() {
    return this._pool.available;
  }

  /** How many connections the pool has open, idle and lent out together. */
  get totalConnections() {
    return this._pool.size;
  }

  /**
   * How many callers are waiting for a connection to be free.
   *
   * A caller that gave up after `acquireTimeoutMillis` is no longer
   * counted. Added in 3.15.0.
   */
  /* Needs lightning-pool 4.14.2: before it, a request that timed out stayed
     in the queue and `pending` kept counting a caller who had left. */
  get pendingAcquires(): number {
    return this._pool.pending;
  }

  /**
   * Opens the `min` connections now, instead of when they are first
   * needed.
   *
   * You never have to call it: a pool starts itself on first use. Call it
   * when the first query should not wait for a connection to open.
   */
  start() {
    return this._pool.start();
  }

  /**
   * Takes a connection out of the pool for the caller's own use.
   *
   * Use it when several statements must run on the same connection, such
   * as around an advisory lock. For one statement use `query()` or
   * `execute()`, and for a transaction use `transaction()`: they give the
   * connection back on their own.
   *
   * Things to know:
   *
   * - It reuses an idle connection, opens a new one if `max` allows, or
   *   waits for one to be given back.
   * - The connection must be given back with `connection.close()` or
   *   `pool.release(connection)`. One that is never given back is lost to
   *   the pool until the pool closes.
   *
   * @example
   * ```ts
   * const connection = await pool.acquire();
   * try {
   *   await connection.query('select pg_advisory_lock($1)', { params: [42] });
   *   await connection.query('update jobs set state = $1 where id = $2', {
   *     params: ['running', 7],
   *   });
   *   await connection.query('select pg_advisory_unlock($1)', { params: [42] });
   * } finally {
   *   await connection.close();
   * }
   * ```
   *
   * @returns A connection reserved for the caller.
   */
  /* Not async itself, for the reason given on Connection.query(). */
  acquire(): Promise<Connection> {
    if (isTraced(tracingChannels.poolAcquire)) {
      const context: PoolAcquireTraceContext = { pool: this };
      return tracingChannels.poolAcquire.tracePromise(
        () => this._acquire(),
        context,
      );
    }
    return this._acquire();
  }

  /**
   * Closes every connection of the pool, and the notification connection
   * if `listen()` opened one.
   *
   * A closed pool refuses further queries with "Pool is closed". Call
   * `start()` to use it again.
   *
   * With `logout`, a pool that reaches PostgreSQL through postgrejs-gateway
   * ends its gateway session as well and forgets the token.
   *
   * @example
   * ```ts
   * await pool.close({ logout: true });
   * ```
   *
   * @param options - `terminateWait` and `logout`; a number is
   *   `terminateWait`. `terminateWait` is how long, in ms, to wait for
   *   running queries to finish before a connection is closed anyway, 10000
   *   by default.
   */
  async close(options?: number | CloseOptions): Promise<void> {
    const { terminateWait, logout } =
      typeof options === 'number' ? { terminateWait: options } : options || {};
    if (logout) this._loggingOut = true;
    this._notificationListeners.removeAllListeners();
    await this._notificationConnection?.close({ terminateWait, logout });
    const ms = terminateWait == null ? 10000 : terminateWait;
    await this._pool.closeAsync(ms);
    if (logout) this.config.gatewayTokenStore!.set(undefined);
    if (!this._closePublished && poolChannels.close.hasSubscribers) {
      this._closePublished = true;
      poolChannels.close.publish({ pool: this });
    }
  }

  /**
   * Runs a script of one or more statements on a pooled connection, then
   * gives the connection back.
   *
   * Use it for scripts and for statements without parameters, such as
   * migrations or `set`/`create` commands. For one statement with
   * parameters, use `query()`.
   *
   * Things to know:
   *
   * - A script takes no `params`. A statement built with the `sql` tag has
   *   its values written into the SQL text as literals.
   * - A transaction the script leaves open, with `autoCommit: false` or a
   *   `BEGIN` of its own, is rolled back when the connection goes back to
   *   the pool. Use `transaction()` to run several statements in one.
   * - With `pipeline` on (per call or in the pool config), the script may
   *   run on a connection that other callers are using at the same time.
   *   See `QueryOptions.pipeline`.
   *
   * @example
   * ```ts
   * const { results } = await pool.execute(`
   *   create table if not exists tags (id serial primary key, name text);
   *   insert into tags (name) values ('red'), ('blue');
   * `);
   * results[1].rowsAffected; // 2
   * ```
   *
   * @param sql - One or more SQL statements, or a statement built with
   * the `sql` tag.
   * @param options - The same options `Connection.execute()` takes.
   * @returns The result of each statement in the script.
   */
  /* Runs with the Simple Query protocol, which carries no parameters. */
  async execute(
    sql: string | QueryRequest,
    options?: PoolScriptExecuteOptions,
  ): Promise<ScriptResult> {
    if (sql instanceof QueryRequest)
      sql = sql.stringify({ ...options, typeMap: options?.typeMap });
    const slot = this._canPipeline(
      options?.pipeline,
      sql,
      options?.autoCommit,
      options?.signal,
    )
      ? this._acquireShared()
      : undefined;
    if (!slot) {
      const connection = await this.acquire();
      try {
        return await connection.execute(sql, options);
      } finally {
        await this._giveBack(connection);
      }
    }
    try {
      const shared = slot.connection || (await slot.promise);
      const result = await shared.execute(sql, options);
      this._checkSharedTransaction(slot, shared);
      return result;
    } finally {
      slot.load--;
    }
  }

  /**
   * Runs one statement on a pooled connection, then gives the connection
   * back.
   *
   * This is the usual way to run a statement through a pool. Use
   * `execute()` for a script of several statements, and `transaction()`
   * when statements must share one transaction.
   *
   * Things to know:
   *
   * - With `cursor: true`, the connection stays with the returned `Cursor`
   *   and goes back to the pool when the cursor closes. A cursor that is
   *   never closed holds its connection until the pool closes.
   * - With `pipeline` on (per call or in the pool config), the statement
   *   may run on a connection that other callers are using at the same
   *   time. See `QueryOptions.pipeline`.
   * - A statement built with the `sql` tag carries its own parameters, so
   *   `params` must not be given as well.
   * - A transaction the statement leaves open, with `autoCommit: false`,
   *   is rolled back when the connection goes back to the pool. Use
   *   `transaction()` to run several statements in one.
   *
   * @example
   * ```ts
   * const result = await pool.query('select id, name from users where id = $1', {
   *   params: [7],
   *   rowDecoder: 'object',
   * });
   * result.rows?.[0]; // { id: 7, name: 'Ada' }
   * ```
   *
   * @example
   * ```ts
   * const { cursor } = await pool.query('select * from events', {
   *   cursor: true,
   *   fetchCount: 500,
   * });
   * for await (const row of cursor!) {
   *   handle(row);
   * }
   * // the loop closed the cursor, and the connection is back in the pool
   * ```
   *
   * @param sql - The statement, or one built with the `sql` tag.
   * @param options - The same options `Connection.query()` takes.
   * @returns The query result, with `cursor` set when `cursor: true` was
   * given.
   * @throws `TypeError` When `sql` was built with the `sql` tag and
   * `options.params` is given as well.
   */
  /* Runs with the Extended Query protocol. The cursor case holds the
     connection because the cursor reads from a portal that lives on it. */
  async query(
    sql: string | QueryRequest,
    options?: PoolQueryOptions,
  ): Promise<QueryResult> {
    if (sql instanceof QueryRequest) {
      if (options?.params)
        throw new TypeError(
          'A statement built with sql`` carries its own parameters; passing `params` as well is ambiguous',
        );
      options = { ...options, params: sql.params };
      sql = sql.sql;
    }
    // A cursor hands the caller something that outlives this call and must
    // keep its own portal on its own connection, so it can never share.
    const slot =
      !options?.cursor &&
      this._canPipeline(
        options?.pipeline,
        sql,
        options?.autoCommit,
        options?.signal,
      )
        ? this._acquireShared()
        : undefined;
    if (!slot) {
      const connection = await this.acquire();
      let result: QueryResult;
      try {
        result = await connection.query(sql, options);
      } catch (e) {
        await this._giveBack(connection);
        throw e;
      }
      // A portal lives only as long as the transaction it was created in,
      // and outside an explicit one that is the implicit transaction any
      // other statement's Sync ends. So a connection carrying an open
      // cursor cannot go back in the pool when this call returns - handing
      // it to the next caller would destroy the cursor's portal, and did
      // ("portal ... does not exist", nondeterministically, depending on
      // which connection that caller happened to get). It goes back when
      // the cursor closes instead, which for-await and `await using` both
      // do on their own; a cursor that is never closed holds its
      // connection until the pool itself is closed.
      if (result.cursor) {
        result.cursor.once('close', () => {
          this._giveBack(connection).catch(e => this.emit('error', e));
        });
        return result;
      }
      await this._giveBack(connection);
      return result;
    }
    try {
      const shared = slot.connection || (await slot.promise);
      const result = await shared.query(sql, options);
      this._checkSharedTransaction(slot, shared);
      return result;
    } finally {
      slot.load--;
    }
  }

  /**
   * Runs `fn` inside a transaction on one pooled connection, then gives
   * the connection back.
   *
   * Use it whenever several statements must commit or roll back together.
   * Separate `pool.query()` calls cannot share a transaction, because each
   * one may get a different connection.
   *
   * Things to know:
   *
   * - The transaction commits when `fn` resolves and rolls back when it
   *   throws.
   * - Run every statement through the connection passed to `fn`, not
   *   through the pool.
   * - The connection goes back to the pool however `fn` ends.
   *
   * @example
   * ```ts
   * const orderId = await pool.transaction(async tx => {
   *   const r = await tx.query('insert into orders (total) values ($1) returning id', {
   *     params: [total],
   *   });
   *   await tx.query('update stock set n = n - 1 where sku = $1', { params: [sku] });
   *   return r.rows?.[0][0];
   * });
   * ```
   *
   * @param fn - Runs inside the transaction, on the acquired connection.
   * @param options - Isolation level, read-only and deferrable.
   * @returns What `fn` returns.
   */
  async transaction<T>(
    fn: (connection: Connection) => Promise<T>,
    options?: TransactionOptions,
  ): Promise<T> {
    const connection = await this.acquire();
    try {
      return await connection.transaction(fn, options);
    } finally {
      await this._giveBack(connection);
    }
  }

  /**
   * Prepares a statement on a pooled connection, which the statement
   * keeps until it is closed.
   *
   * Use it to run the same statement many times in a row. For a single
   * run, `query()` is simpler.
   *
   * Things to know:
   *
   * - The statement holds its connection out of the pool until its
   *   `close()` is called. One that is never closed keeps the connection
   *   for good.
   * - `await using` closes the statement at the end of the scope.
   *
   * @example
   * ```ts
   * await using statement = await pool.prepare(
   *   'insert into events (kind) values ($1)',
   * );
   * for (const kind of ['open', 'click', 'close']) {
   *   await statement.execute({ params: [kind] });
   * }
   * ```
   *
   * @param sql - The statement to prepare.
   * @param options - Declared parameter types.
   * @returns The prepared statement, ready to execute.
   */
  async prepare(
    sql: string,
    options?: StatementPrepareOptions,
  ): Promise<PreparedStatement> {
    const connection = await this.acquire();
    let statement: PreparedStatement;
    try {
      statement = await connection.prepare(sql, options);
    } catch (e) {
      // No statement means no close() to give the connection back
      await this._giveBack(connection);
      throw e;
    }
    statement.once('close', () => {
      this._giveBack(connection).catch(e => this.emit('error', e));
    });
    return statement;
  }

  /**
   * Gives a connection taken with `acquire()` back to the pool.
   *
   * Prefer `connection.close()`. Unlike it, `release()` does not roll back
   * a transaction left open on the connection or drop its `LISTEN`
   * subscriptions first. Use `release()` only when the connection is known
   * to be clean.
   *
   * @param connection - The connection to give back.
   */
  release(connection: Connection): Promise<void> {
    return this._pool.releaseAsync(getIntlConnection(connection));
  }

  /**
   * Subscribes to a `NOTIFY` channel.
   *
   * Use it to receive notifications through a pool. Notifications are
   * not received on pooled connections: the first `listen()` opens one
   * extra connection outside the pool, and every channel shares it.
   *
   * Things to know:
   *
   * - `unListen()` of the last channel, or `unListenAll()`, closes the
   *   extra connection. So does `close()`.
   * - If that connection drops, the pool reconnects and subscribes to
   *   every channel again, then emits `reconnect`. The `reconnect` hook of
   *   the configuration decides when, every 500 ms without one.
   * - Notifications sent while it was down are lost.
   *
   * @example
   * ```ts
   * await pool.listen('orders', msg => {
   *   console.log(msg.channel, msg.payload);
   * });
   * await pool.query(`notify orders, 'order 42 shipped'`);
   * ```
   *
   * @param channel - The channel to subscribe to.
   * @param callback - Called with each notification on it.
   */
  /* A pooled connection cannot carry a subscription: it goes back to the
     pool, and the next caller would receive the notifications.

     The channel name is normalized here as well as in
     Connection.listen(), because this emitter's keys have to be the same
     strings the inner connection registers or unListen() would miss
     them. And the test below is per channel: it used to be enough that
     the shared connection existed, so a second channel added after the
     first was recorded here but never reached the server - the same root
     cause as the one fixed one layer up. */
  async listen(channel: string, callback: NotificationCallback) {
    channel = normalizeChannelName(channel);
    const alreadyListening =
      !!this._notificationListeners.listenerCount(channel);
    this._notificationListeners.on(channel, callback);
    if (!this._notificationConnection) {
      await this._initNotificationConnection();
    } else if (!alreadyListening) {
      await this._notificationConnection.listen(channel, callback);
    }
  }

  /**
   * Drops every callback on one channel, and closes the notification
   * connection when it was the last one.
   *
   * @param channel - The channel to unsubscribe from.
   */
  async unListen(channel: string) {
    channel = normalizeChannelName(channel);
    this._notificationListeners.removeAllListeners(channel);
    if (!this._notificationListeners.eventNames().length) {
      await this.unListenAll();
    } else if (this._notificationConnection)
      await this._notificationConnection.unListen(channel);
  }

  /**
   * Drops every callback on every channel and closes the connection the
   * pool was keeping for them.
   */
  async unListenAll() {
    this._notificationListeners.removeAllListeners();
    if (this._notificationConnection) {
      const conn = this._notificationConnection;
      this._notificationConnection = undefined;
      await conn.close();
    }
  }

  protected async _acquire(): Promise<Connection> {
    const intlCon = await this._pool.acquire();
    /* c8 ignore start */
    if (this.listenerCount('debug')) {
      this.emit('debug', {
        location: 'Pool.acquire',
        pool: this,
        message: `[${intlCon.processID}] acquired`,
      });
    }
    /* c8 ignore stop */
    const connection = new Connection(this, intlCon);
    /* c8 ignore next */
    if (this.listenerCount('debug'))
      connection.on('debug', (...args) => this.emit('debug', ...args));
    if (this.listenerCount('execute'))
      connection.on('execute', (...args) => this.emit('execute', ...args));
    if (this.listenerCount('query'))
      connection.on('query', (...args) => this.emit('query', ...args));
    // Forwarded with the connection that raised it, the way 'destroy'
    // names its own subject: a caller using pool.query() never sees the
    // Connection, so without this a notice raised by their statement has
    // nowhere to go at all.
    if (this.listenerCount('notice'))
      connection.on('notice', msg => this.emit('notice', msg, connection));
    return connection;
  }

  /**
   * Gives back a connection the pool acquired for one of its own methods,
   * rolling back a transaction left open on it first.
   */
  /* `autoCommit: false`, a bare BEGIN or a procedure can leave one open, and
     the caller has no connection to commit it on. Returned as it was, the
     connection took the next caller's writes into that transaction: they
     reported success and were never committed. One that cannot be rolled
     back is destroyed, so it is never handed out. */
  protected async _giveBack(connection: Connection): Promise<void> {
    if (connection.inTransaction) {
      try {
        await connection.rollback();
      } catch {
        await this._pool.destroyAsync(getIntlConnection(connection));
        return;
      }
    }
    await this.release(connection);
  }

  /**
   * A pooled connection reported that its socket closed. `reason` is set
   * only when that was not asked for - see PgSocket._handleClose().
   */
  protected _onConnectionClosed(intlCon: IntlConnection, reason?: Error) {
    if (reason) this._destroyReasons.set(intlCon, reason);
    this._pool.destroy(intlCon);
  }

  /**
   * The pool has removed a connection. `destroy` fires the same way for an
   * ordinary eviction (idle timeout, close(), a failed validate) as for a
   * connection that died, so the reason is what tells them apart - an
   * admin kill, a failover and a network fault were otherwise
   * indistinguishable from a timeout, with nothing at all reported when
   * the connection had no query in flight to reject.
   */
  protected _onConnectionDestroyed(intlCon: IntlConnection) {
    const reason = this._destroyReasons.get(intlCon);
    if (reason) this._destroyReasons.delete(intlCon);
    this.emit('destroy', intlCon, reason);
    if (!reason) return;
    // Reported on 'error' as well, which is where pg puts a pooled
    // connection dying and where code ported from it listens. Safe to do
    // unconditionally here: SafeEventEmitter drops an 'error' that has no
    // listener instead of throwing, so this cannot turn a recovery the
    // pool already made into a crashed process. The error names the pid
    // and carries the socket error as its cause; no second argument, so
    // the existing `(err, meta)` shape lightning-pool emits for a
    // connection that could not be created stays unambiguous.
    this.emit('error', reason);
  }

  /**
   * Whether a one-shot query may share a pooled connection with the
   * queries already in flight on it.
   *
   * **Opt-in**, per call or with `pipeline: true` on the pool. It is
   * worth asking for - `max` stops being a ceiling on concurrent
   * queries and becomes one on connections, and a burst of 500 through
   * a pool of 10 measured 12ms against 29ms - but it is not the default,
   * because it moves the query onto a connection other callers are
   * using and session state there stops being the caller's own.
   *
   * The exclusions below are not policy, they are statements that need a
   * connection to themselves for longer than the call takes to resolve:
   * a cursor reads from a portal afterwards, a transaction spans later
   * statements, a COPY holds the connection mid-stream,
   * `autoCommit: false` says a transaction is being managed by hand, and an
   * `AbortSignal` cancels by tearing down whatever the connection is
   * doing - which, shared, is not only this query.
   */
  protected _canPipeline(
    pipeline: boolean | undefined,
    sql: string,
    autoCommit: boolean | undefined,
    signal: AbortSignal | undefined,
  ): boolean {
    return (
      (pipeline != null ? pipeline : this.config.pipeline === true) &&
      !signal &&
      this._pipelineMaxQueries > 1 &&
      this._pipelineMaxConnections > 0 &&
      autoCommit !== false &&
      this.config.autoCommit !== false &&
      !startsTransaction(sql) &&
      !startsCopy(sql)
    );
  }

  /**
   * Picks the pooled connection a pipelined query should ride on, or
   * undefined when the caller should take a connection of its own.
   *
   * Deliberately synchronous: it must never await, because everything in a
   * Promise.all() burst has to pick its connection and reach execute()
   * within a single event loop tick for PgSocket to coalesce the whole
   * burst into one write per connection. Opening another connection is
   * started here but never awaited by the caller that triggered it.
   */
  protected _acquireShared(): PipelineSlot | undefined {
    const slots = this._pipelineSlots;
    const l = slots.length;
    let best: PipelineSlot | undefined;
    let slot: PipelineSlot;
    let i: number;
    for (i = 0; i < l; i++) {
      slot = slots[i];
      /* c8 ignore next */
      if (slot.connection?.inTransaction) continue;
      if (!best || slot.load < best.load) best = slot;
    }
    if ((!best || best.load > 0) && l < this._pipelineMaxConnections)
      return this._growPipeline();
    if (!best || best.load >= this._pipelineMaxQueries) return undefined;
    best.load++;
    return best;
  }

  /**
   * Starts borrowing one more connection and returns its slot right away,
   * already carrying the caller that triggered the growth.
   */
  protected _growPipeline(): PipelineSlot {
    const slot = { load: 1 } as PipelineSlot;
    slot.promise = this.acquire().then(
      connection => {
        slot.connection = connection;
        connection.once('idle', () => {
          this._dropPipelineSlot(slot);
          this._giveBack(connection).catch(e => this.emit('error', e));
        });
        return connection;
      },
      e => {
        this._dropPipelineSlot(slot);
        throw e;
      },
    );
    this._pipelineSlots.push(slot);
    return slot;
  }

  /**
   * Stops new queries joining a slot. Queries already on it are unaffected.
   */
  protected _dropPipelineSlot(slot: PipelineSlot): void {
    const i = this._pipelineSlots.indexOf(slot);
    if (i >= 0) this._pipelineSlots.splice(i, 1);
  }

  /**
   * Backstop for a transaction startsTransaction() could not see coming -
   * one opened inside a stored procedure, for instance. The connection is
   * still sound, but nothing else may join it while it is in a
   * transaction, so the slot goes away and the connection returns to the
   * pool once its own queries finish.
   */
  protected _checkSharedTransaction(
    slot: PipelineSlot,
    connection: Connection,
  ): void {
    if (connection.inTransaction) this._dropPipelineSlot(slot);
  }

  protected async _initNotificationConnection() {
    if (this._notificationConnection) return;
    /* The connection reconnects and subscribes again by itself, with the
       pool's reconnect hook when it has one and every 500 ms when not,
       which is what the pool did before the hook existed. */
    const conn = (this._notificationConnection = new Connection({
      ...this.config,
      reconnect: this.config.reconnect || (() => 500),
    }));
    conn.on('reconnect', event => this.emit('reconnect', event));
    await conn.connect();
    const channels = this._notificationListeners.eventNames();
    for (const channel of channels) {
      const fns = this._notificationListeners.listeners(channel);
      for (const fn of fns) {
        await conn.listen(channel as string, fn as any);
      }
    }
  }
}
