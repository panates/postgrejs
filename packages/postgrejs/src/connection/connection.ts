import { updateErrorMessage } from '@jsopen/objects';
import { ConnectionState, DataTypeOIDs } from '../constants.js';
import type { ConnectionEvents } from '../interfaces/connection-events.js';
import type {
  CopyFromRowsOptions,
  CopyFromRowsResult,
} from '../interfaces/copy-from-rows-options.js';
import type { ConnectionConfiguration } from '../interfaces/database-connection-params.js';
import type { FunctionCallOptions } from '../interfaces/function-call-options.js';
import type { FunctionCallResult } from '../interfaces/function-call-result.js';
import type { CloseOptions, ReconnectHook } from '../interfaces/gateway.js';
import type { PipelineRequest } from '../interfaces/pipeline-request.js';
import type { ProtocolNegotiation } from '../interfaces/protocol-negotiation.js';
import type { QueryOptions } from '../interfaces/query-options.js';
import type { QueryResult } from '../interfaces/query-result.js';
import type { ScriptExecuteOptions } from '../interfaces/script-execute-options.js';
import type { ScriptResult } from '../interfaces/script-result.js';
import type { StatementPrepareOptions } from '../interfaces/statement-prepare-options.js';
import type { TransactionOptions } from '../interfaces/transaction-options.js';
import type { ConnectionLostError } from '../protocol/connection-lost-error.js';
import type { DatabaseError } from '../protocol/database-error.js';
import type { Protocol } from '../protocol/protocol.js';
import { SafeEventEmitter } from '../safe-event-emitter.js';
import {
  type ExecuteTraceContext,
  isTraced,
  type PipelineTraceContext,
  type PrepareTraceContext,
  type QueryTraceContext,
  tracingChannels,
} from '../tracing.js';
import type { Maybe, Nullable, OID } from '../types.js';
import { withAbortSignal } from '../util/abort-signal.js';
import { normalizeChannelName } from '../util/channel-name.js';
import type { CopyRowSource } from '../util/copy-from-rows.js';
import { escapeIdentifier } from '../util/escape-identifier.js';
import { QueryRequest } from '../util/sql-tag.js';
import {
  isUnspecifiedParam,
  needsNumericParam,
} from '../util/unspecified-param.js';
import { BindParam } from './bind-param.js';
import type { CopyFromStream, CopyToStream } from './copy-stream.js';
import { IntlConnection } from './intl-connection.js';
import { LargeObject, LargeObjectMode } from './large-object.js';
import type { Pool } from './pool.js';
import { PreparedStatement, runStatement } from './prepared-statement.js';

/** One `NOTIFY` as the server delivered it: its channel, payload and sender. */
export type NotificationMessage = Protocol.NotificationResponseMessage;
/** What `listen()` calls with each notification on its channel. */
export type NotificationCallback = (msg: NotificationMessage) => any;

const CAPTURE_STACK_TRACE_LIMIT = 5;

/** Names the savepoint a nested transaction() scope takes. */
let transactionScopeCounter = 0;

/**
 * One session on one PostgreSQL server.
 *
 * Use it when one piece of code needs a session of its own: a script, a
 * migration, or a long-lived `listen()`. For a server that handles many
 * requests at once, use a `Pool`, which hands out connections and takes
 * them back.
 *
 * Things to know:
 *
 * - Create it from a configuration object, a connection string, or
 *   nothing. With nothing, it reads the same environment variables as
 *   `psql` (`PGHOST`, `PGDATABASE`, `PGUSER` and the rest).
 * - `connect()` opens it and `close()` ends it. A connection taken from a
 *   `Pool` goes back to the pool on `close()`.
 * - `await using` closes it at the end of the scope.
 * - Every query method accepts an `AbortSignal`.
 * - Its events and their arguments are listed in `ConnectionEvents`.
 *
 * @example
 * ```ts
 * import { Connection } from 'postgrejs';
 *
 * const connection = new Connection('postgres://localhost/mydb');
 * await connection.connect();
 * const result = await connection.query(
 *   'select * from customers where id = $1',
 *   { params: [42] },
 * );
 * await connection.close();
 * ```
 *
 * @example
 * ```ts
 * await using connection = new Connection();
 * await connection.connect();
 * await connection.query('select 1');
 * // closed here, at the end of the scope
 * ```
 */
export class Connection
  extends SafeEventEmitter<ConnectionEvents>
  implements AsyncDisposable
{
  protected _pool?: Pool;
  protected _intlCon: IntlConnection;
  protected _notificationListeners?: SafeEventEmitter;
  protected _closing = false;
  /** The reconnect under way after a loss, if one is. */
  protected _reconnecting?: ReconnectRun;

  /**
   * Used by `Pool` to hand out its connections. Application code does not
   * call this overload.
   *
   * @param pool - The pool this connection belongs to.
   * @param intlCon - The internals it is a handle on.
   */
  constructor(pool: Pool, intlCon: IntlConnection);
  /**
   * Creates a connection. It does not connect until `connect()` is called.
   *
   * @param config - How to reach the server: an object, a connection
   *   string, or nothing to read it all from the environment.
   */
  constructor(config?: ConnectionConfiguration | string);
  constructor(arg0: any, arg1?: any) {
    super();
    if (
      arg0 &&
      typeof arg0 === 'object' &&
      typeof arg0.acquire === 'function'
    ) {
      this._pool = arg0;
      this._intlCon = arg1;
    } else {
      this._intlCon = new IntlConnection(arg0);
      // 'error' rather than 'close': it fires only for a connection that
      // was up, so a connect() that failed is not taken for a loss.
      this._intlCon.on('error', (reason: ConnectionLostError) =>
        this._handleLost(reason),
      );
    }
    this._intlCon.owner = this;
  }

  /** The configuration this connection was created with. */
  get config(): ConnectionConfiguration {
    return this._intlCon.config;
  }

  /** Whether a transaction is open on this connection. */
  get inTransaction(): boolean {
    return this._intlCon.inTransaction;
  }

  /** The current state of the connection, one of `ConnectionState`. */
  get state(): ConnectionState {
    return this._intlCon.state;
  }

  /**
   * The server process ID of this session. Undefined before the connection
   * is opened.
   */
  get processID(): Maybe<number> {
    return this._intlCon.processID;
  }

  /**
   * The host this connection reached. With several `hosts` configured,
   * this is the one it ended up on, which `config.host` does not say.
   * Undefined before the connection is opened.
   *
   * Added in 3.15.0.
   */
  get host(): Maybe<string> {
    return this._intlCon.host;
  }

  /**
   * The port of {@link Connection.host}, 5432 unless configured. Undefined
   * before the connection is opened.
   *
   * Added in 3.15.0.
   */
  get port(): Maybe<number> {
    return this._intlCon.port;
  }

  /**
   * The run-time parameters the server reported for this session, by name:
   * `server_version`, `TimeZone`, `client_encoding` and the like. It is
   * kept up to date when the server reports a change.
   */
  /* The server reports these with ParameterStatus messages, at startup and
     again whenever one changes. */
  get sessionParameters(): Record<string, string> {
    return this._intlCon.sessionParameters;
  }

  /**
   * The server's NegotiateProtocolVersion reply, if it sent one while
   * connecting. It is set only when the server did not support the
   * requested protocol version or a `_pq_.*` option. Check it if such a
   * feature, like `longCancelKey`, seems to have no effect.
   */
  get protocolNegotiation(): Maybe<ProtocolNegotiation> {
    return this._intlCon.protocolNegotiation;
  }

  /**
   * The secret key the server issued for this session. `cancel()` sends it
   * with {@link Connection.processID} to identify the session. It is 4
   * bytes by default, up to 256 bytes with `longCancelKey`. Undefined
   * before the connection is opened.
   */
  /* A Buffer since 3.1.0, when variable-length keys came in; it was a
     number before that. */
  get secretKey(): Maybe<Buffer> {
    return this._intlCon.secretKey;
  }

  /**
   * How many queries this connection is running right now. It is more than
   * one only when queries were pipelined. The server answers them in order
   * either way.
   */
  get runningQueryCount(): number {
    return this._intlCon.runningQueryCount;
  }

  /**
   * Opens the connection to the server.
   *
   * Does nothing if the connection is already open. When `config` sets a
   * `schema` or `timezone`, they are applied before this resolves.
   *
   * @example
   * ```ts
   * const connection = new Connection({ host: 'localhost', database: 'mydb' });
   * await connection.connect();
   * ```
   */
  async connect(): Promise<void> {
    await this._captureErrorStack(this._intlCon.connect());
    if (this.state === ConnectionState.READY) this._closing = false;
  }

  /**
   * Closes the connection, or returns it to its `Pool`.
   *
   * Things to know:
   *
   * - A connection taken from a `Pool` goes back to the pool, keeps its
   *   socket, and emits `release`.
   * - It first drops every `listen()` subscription and rolls back a
   *   transaction that is still open.
   * - On a connection that is already closed or closing, it does nothing.
   * - With queries still running and `terminateWait` above zero, it waits
   *   up to that long for them. If they are still running then, it emits
   *   `terminate` and closes anyway. Without `terminateWait` it does not
   *   wait.
   * - It stops a reconnect that the `reconnect` hook started.
   * - With `logout`, a connection through postgrejs-gateway ends its
   *   gateway session, so the other connections of the session close and
   *   the token stops working. A pooled connection is then closed rather
   *   than returned. On a connection that is already closed, `logout`
   *   only forgets the token, and the gateway ends the session once it
   *   has been idle for its timeout.
   *
   * @example
   * ```ts
   * await connection.close({ logout: true });
   * ```
   *
   * @param options - `terminateWait` and `logout`; a number is
   *   `terminateWait`, how long to wait for running queries, in ms.
   */
  async close(options?: number | CloseOptions): Promise<void> {
    const { terminateWait, logout } =
      typeof options === 'number' ? { terminateWait: options } : options || {};
    // Read before the callbacks go: _close() still has to tell the server
    const listening = !!this._notificationListeners?.eventNames().length;
    this._notificationListeners?.removeAllListeners();
    this._stopReconnect();
    if (this.state === ConnectionState.CLOSED) {
      if (logout) await this._intlCon.close(true);
      return;
    }
    if (this._closing) return;
    /* c8 ignore start */
    if (this.listenerCount('debug')) {
      this.emit('debug', {
        location: 'Connection.close',
        connection: this,
        message: `[${this.processID}] closing`,
      });
    }
    /* c8 ignore stop */

    this._closing = true;
    if (
      this._intlCon.refCount > 0 &&
      typeof terminateWait === 'number' &&
      terminateWait > 0
    ) {
      const startTime = Date.now();
      return this._captureErrorStack(
        new Promise((resolve, reject) => {
          /* c8 ignore start */
          if (this.listenerCount('debug')) {
            this.emit('debug', {
              location: 'Connection.close',
              connection: this,
              message: `[${this.processID}] waiting active queries`,
            });
          }
          /* c8 ignore stop */
          const timer = setInterval(() => {
            if (
              this._intlCon.refCount <= 0 ||
              Date.now() > startTime + terminateWait
            ) {
              clearInterval(timer);
              if (this._intlCon.refCount > 0) {
                /* c8 ignore start */
                if (this.listenerCount('debug')) {
                  this.emit('debug', {
                    location: 'Connection.close',
                    connection: this,
                    message: `[${this.processID}] terminate`,
                  });
                }
                /* c8 ignore stop */
                this.emit('terminate');
              }
              this._close(logout, true, listening).then(resolve).catch(reject);
            }
          }, 50);
        }),
      );
    }
    await this._close(logout, terminateWait != null, listening);
  }

  /**
   * Runs a script of one or more SQL statements, separated by semicolons.
   *
   * Use it for scripts: migrations, schema setup, or several statements
   * with no parameters. For one statement with parameters, use `query()`.
   *
   * Things to know:
   *
   * - The script takes no separate parameters. A statement built with the
   *   `sql` tag has its values written into the text as literals.
   * - The result has one entry in `results` per statement.
   *
   * @example
   * ```ts
   * const { results } = await connection.execute(
   *   'begin; select 1 as one, 2 as two; commit;',
   * );
   * results[1].command; // 'SELECT'
   * results[1].rows; // [[1, 2]]
   * ```
   *
   * @param sql - The script, or a statement built with the `sql` tag.
   * @param options - Row shape, type mapping, timing, signal.
   * @returns One result per statement in the script.
   * @throws TypeError When a value in a tagged statement cannot be written
   *   as a literal. `query()` can send it instead.
   * @throws DatabaseError When the server refuses a statement.
   */
  /* Runs over the Simple Query protocol, which carries no separate
     parameters: that is why a tagged statement is stringified with its
     values as literals. Not async itself, for the reason given on
     query(). */
  execute(
    sql: string | QueryRequest,
    options?: ScriptExecuteOptions,
  ): Promise<ScriptResult> {
    if (typeof sql === 'object' && sql instanceof QueryRequest) {
      try {
        sql = sql.stringify({ ...options, typeMap: options?.typeMap });
      } catch (e) {
        return Promise.reject(e);
      }
    }
    if (isTraced(tracingChannels.execute)) {
      const context: ExecuteTraceContext = { sql, connection: this };
      return tracingChannels.execute.tracePromise(
        () => this._runExecute(context.sql, options),
        context,
      );
    }
    return this._runExecute(sql, options);
  }

  /**
   * Calls a server function by its OID, without SQL.
   *
   * You rarely need this. To call a function, run
   * `select my_function($1)` with `query()`, which encodes the arguments
   * and decodes the result for you.
   *
   * Things to know:
   *
   * - Arguments and the result are raw bytes, not JavaScript values. You
   *   encode and decode them yourself. A `DataType`'s
   *   `encodeBinary`/`decodeBinary` shows the format a type expects.
   * - Text format is the default for both. `argFormats` and `resultFormat`
   *   switch to binary.
   * - `result` is `null` when the function returns SQL NULL.
   *
   * @example
   * ```ts
   * import { DataFormat } from 'postgrejs';
   *
   * const found = await connection.query(
   *   `select oid from pg_proc where proname = 'int4pl'`,
   * );
   * const oid = Number(found.rows![0][0]);
   * const a = Buffer.alloc(4);
   * a.writeInt32BE(2);
   * const b = Buffer.alloc(4);
   * b.writeInt32BE(3);
   * const { result } = await connection.callFunction(oid, [a, b], {
   *   argFormats: [DataFormat.binary],
   *   resultFormat: DataFormat.binary,
   * });
   * result?.readInt32BE(); // 5
   * ```
   *
   * @param functionId - OID of the function to call.
   * @param args - Each argument as already-encoded bytes, or `null` for
   *   SQL NULL.
   * @param options - The format of the arguments and of the result, and a
   *   signal to cancel the call with.
   * @returns The function's result, still as raw bytes.
   */
  /* This is the legacy Function Call sub-protocol. SELECT func(...) over
     the Simple or Extended Query protocol (what execute() and query() use,
     and what every current PostgreSQL client uses) superseded it. It is
     kept only for wire-protocol completeness. */
  callFunction(
    functionId: OID,
    args: Maybe<Nullable<Buffer>>[],
    options?: FunctionCallOptions,
  ): Promise<FunctionCallResult> {
    return withAbortSignal(
      options?.signal,
      () => this._intlCon.cancel(),
      () =>
        this._captureErrorStack(
          this._intlCon.callFunction(functionId, args, options),
          this.callFunction,
        ),
    );
  }

  /**
   * Runs one statement and returns its result.
   *
   * This is the method to use for most statements. For a script of
   * several statements, use `execute()`. For several independent
   * statements in one round trip, use `pipeline()`.
   *
   * Things to know:
   *
   * - Parameters (`$1`, `$2` and so on) are sent separately from the SQL,
   *   so nothing has to be escaped into the text.
   * - A statement built with the `sql` tag carries its own parameters.
   *   Passing `params` as well is an error.
   * - A statement run a few times is prepared and reused on this
   *   connection without being asked for.
   * - `cursor: true` returns a `Cursor` in `result.cursor` instead of the
   *   rows.
   * - Rows are arrays unless `objectRows` is set.
   *
   * @example
   * ```ts
   * const result = await connection.query(
   *   'select id, name from customers where city = $1',
   *   { params: ['Berlin'], objectRows: true },
   * );
   * result.rows; // [{ id: 1, name: 'Ada' }, ...]
   * ```
   *
   * @example
   * ```ts
   * import { sql } from 'postgrejs';
   *
   * const result = await connection.query(
   *   sql`update customers set city = ${city} where id = ${id}`,
   * );
   * result.rowsAffected; // 1
   * ```
   *
   * @example
   * ```ts
   * await connection.startTransaction();
   * const { cursor } = await connection.query('select * from events', {
   *   cursor: true,
   * });
   * let row;
   * while ((row = await cursor!.next())) handle(row);
   * await cursor!.close();
   * await connection.commit();
   * ```
   *
   * @param sql - The statement, or one built with the `sql` tag.
   * @param options - Parameters, row shape, type mapping, cursor, signal.
   * @returns The rows, the command tag, and what the columns were.
   * @throws TypeError When a `sql` tag statement is given with `params`.
   * @throws DatabaseError When the server refuses the statement.
   */
  /* Not async itself: the untraced path hands back _runQuery()'s own promise
     rather than wrapping it in another one, and query() stays on the
     synchronous stack _captureErrorStack() trims at. */
  query(
    sql: string | QueryRequest,
    options?: QueryOptions,
  ): Promise<QueryResult> {
    if (sql instanceof QueryRequest) {
      if (options?.params)
        return Promise.reject(
          new TypeError(
            'A statement built with sql`` carries its own parameters; passing `params` as well is ambiguous',
          ),
        );
      options = { ...options, params: sql.params };
      sql = sql.sql;
    }
    if (isTraced(tracingChannels.query)) {
      const context: QueryTraceContext = {
        sql,
        paramCount: options?.params?.length ?? 0,
        connection: this,
      };
      return tracingChannels.query.tracePromise(
        () => this._runQuery(context.sql, options),
        context,
      );
    }
    return this._runQuery(sql, options);
  }

  /**
   * Runs a `COPY ... TO STDOUT` and returns its output as a readable
   * stream.
   *
   * Use it to export a table or query result in bulk, as text, CSV or
   * binary. For rows as JavaScript values, use `query()` with a cursor.
   *
   * Things to know:
   *
   * - The stream carries the raw bytes the server sends, in the format the
   *   statement asked for. Nothing is decoded.
   * - It resolves as soon as the server accepts the copy, so a large
   *   export is never held in memory.
   * - A slow consumer pauses the connection instead of buffering.
   * - The stream's `rowCount` is set before the stream ends.
   * - Consume or destroy the stream. Until the copy finishes, the
   *   connection is still busy with the statement.
   *
   * @example
   * ```ts
   * import fs from 'node:fs';
   * import { pipeline } from 'node:stream/promises';
   *
   * const out = await connection.copyTo('COPY users TO STDOUT (FORMAT csv)');
   * await pipeline(out, fs.createWriteStream('users.csv'));
   * console.log(out.rowCount);
   * ```
   *
   * @param sql - A `COPY ... TO STDOUT` statement.
   * @returns A readable stream of the copy's output.
   * @throws DatabaseError When the server refuses the statement.
   */
  /* The chunks are handed on as they arrive from the socket, without
     being copied. */
  async copyTo(sql: string): Promise<CopyToStream> {
    /* c8 ignore start */
    if (this.listenerCount('debug')) {
      this.emit('debug', {
        location: 'Connection.copyTo',
        connection: this,
        message: `[${this.processID}] copyTo | ${sql}`,
        sql,
      });
    }
    /* c8 ignore stop */
    if (this.listenerCount('execute')) this.emit('execute', sql);
    return await this._captureErrorStack(this._intlCon.copyTo(sql)).catch(
      (e: DatabaseError) => {
        throw this._handleError(e, sql);
      },
    );
  }

  /**
   * Runs several different statements in one round trip.
   *
   * Use it for a few independent statements that belong together. To run
   * one statement with many sets of parameters, use
   * `PreparedStatement.executeBatch()` instead.
   *
   * Things to know:
   *
   * - The statements run in one transaction, unless one is already open.
   * - If a statement fails, the ones after it do not run. The error's
   *   `failedIndex` says which one failed.
   * - A statement cannot use the result of an earlier one: all of them are
   *   sent before any reply comes back.
   * - Results come back in the order the statements were given.
   * - An empty array returns an empty array without contacting the server.
   *
   * @example
   * ```ts
   * const [renamed, , total] = await connection.pipeline([
   *   sql`update users set name = ${name} where id = ${id}`,
   *   sql`insert into audit(msg) values (${msg})`,
   *   sql`select count(*)::int as n from users`,
   * ]);
   * renamed.rowsAffected; // 1
   * total.rows?.[0]; // [42]
   * ```
   *
   * @param requests - Statements to run, as `sql` tag output, plain SQL
   *   strings, or `{ sql, params, paramTypes }` objects. `paramTypes`
   *   declares that statement's parameter OIDs, as `query()`'s option of the
   *   same name does.
   * @param options - Applied to every statement, apart from `fetchCount`
   *   and `cursor`, which a pipeline cannot honor.
   * @returns One `QueryResult` per statement, in the order they were given.
   * @throws TypeError When `requests` is not an array.
   * @throws Error When `options.cursor` is set: every statement runs to
   *   completion under one Sync, so there is no portal left to fetch from.
   * @throws DatabaseError When the server rejects a statement. Its
   *   `failedIndex` is the position of that statement in `requests`.
   */
  /* Every Parse/Bind/Describe/Execute goes out before any response is
     waited for, and a single Sync closes the lot. Twenty statements
     measured 2.3ms against 5.0ms for the same calls through Promise.all(),
     which PostgreJS already pipelines: the single Sync spares the server
     finishing an implicit transaction and answering ReadyForQuery twenty
     times, so socket reads drop from twenty to one. The three rules above
     follow from that framing. fetchCount does not apply, since a portal
     suspended mid-pipeline would break the mapping of results to
     statements. */
  async pipeline(
    requests: (string | QueryRequest | PipelineRequest)[],
    options: QueryOptions = {},
  ): Promise<QueryResult[]> {
    if (!Array.isArray(requests))
      throw new TypeError('pipeline() requires an array of statements');
    if (options.cursor)
      throw new Error(
        'pipeline() cannot return a cursor - every statement runs to ' +
          'completion under one Sync, so there is no portal left to fetch from',
      );
    if (!requests.length) return [];
    const normalized = requests.map(r =>
      typeof r === 'string'
        ? { sql: r }
        : {
            sql: r.sql,
            params: r.params,
            paramTypes: (r as PipelineRequest).paramTypes,
          },
    );
    /* c8 ignore start */
    if (this.listenerCount('debug')) {
      this.emit('debug', {
        location: 'Connection.pipeline',
        connection: this,
        message: `[${this.processID}] pipeline | ${normalized.length} statements`,
      });
    }
    /* c8 ignore stop */
    if (isTraced(tracingChannels.pipeline)) {
      const context: PipelineTraceContext = {
        statements: normalized.map(r => ({
          sql: r.sql,
          paramCount: r.params?.length ?? 0,
        })),
        connection: this,
      };
      return tracingChannels.pipeline.tracePromise(() => {
        const l = normalized.length;
        let i: number;
        for (i = 0; i < l; i++) normalized[i].sql = context.statements[i].sql;
        return this._runPipeline(normalized, options);
      }, context);
    }
    return this._runPipeline(normalized, options);
  }

  /**
   * Loads many rows into a table in one `COPY` statement.
   *
   * This is the fastest way to write many rows. Use it instead of one
   * INSERT per row. Values are encoded from their JavaScript types to the
   * table's column types, so you do not format anything. To send text or
   * CSV you already have, use `copyFrom()` instead.
   *
   * Things to know:
   *
   * - A row is an array in column order, or an object read by column name.
   * - `source` can be an array, any iterable, an async iterable or a
   *   `Readable`. A source larger than memory streams in.
   * - The next row is read only when the previous chunk has been sent, so
   *   a slow server slows the source down instead of growing a queue.
   * - Column types are read from the server unless `columnTypes` gives
   *   them. They must match the table exactly.
   * - A column whose type cannot be sent in binary is rejected before any
   *   row is sent.
   * - A value that does not fit its column (`'abc'` for an integer) stops
   *   the copy, naming the row and column. `onInvalidValue` can set it to
   *   NULL or skip the row instead, and the result counts how often.
   * - NaN and Infinity in a float or numeric column are valid values, not
   *   errors.
   *
   * @example
   * ```ts
   * const { rowCount } = await connection.copyFromRows('customers', [
   *   [1, 'Ada', new Date()],
   *   [2, 'Grace', new Date()],
   * ]);
   * rowCount; // 2
   * ```
   *
   * @example
   * ```ts
   * async function* readUsers() {
   *   for await (const user of userSource) yield [user.id, user.name];
   * }
   * await connection.copyFromRows('users', readUsers(), {
   *   columns: ['id', 'name'],
   *   onInvalidValue: 'skip',
   * });
   * ```
   *
   * @param table - The destination table, optionally schema-qualified.
   * @param source - The rows to load.
   * @param options - The columns and their types, the type map, the chunk
   *   size in bytes, and what to do with an invalid value.
   * @returns How many rows the server took, and how many rows were skipped
   *   or values set to NULL under `onInvalidValue`.
   * @throws Error When a value cannot be encoded and `onInvalidValue` is
   *   `'throw'`, or a column's type has no binary encoder. The copy is
   *   abandoned and the connection stays usable.
   * @throws DatabaseError When the server refuses the statement or a row,
   *   which ends the copy.
   */
  /* Runs COPY ... FROM STDIN in PostgreSQL's binary format. Rows are
     pulled, not pushed: the source is asked for the next row only once the
     previous chunk has reached the socket. Reading the column types costs
     one round trip; they have to be exact because binary COPY does no
     conversion. PostgreSQL stores NaN and Infinity in float and numeric
     columns as values distinct from NULL, so they go through untouched.

     Binary is both faster and cheaper to produce than text: 200,000 rows of
     int4/text/float8/timestamptz measured 232ms against 483ms for the
     equivalent CSV copyFrom(), client-side encoding included, because
     writing an int32 costs less than formatting a decimal string. */
  async copyFromRows(
    table: string,
    source: CopyRowSource,
    options?: CopyFromRowsOptions,
  ): Promise<CopyFromRowsResult> {
    /* c8 ignore start */
    if (this.listenerCount('debug')) {
      this.emit('debug', {
        location: 'Connection.copyFromRows',
        connection: this,
        message: `[${this.processID}] copyFromRows | ${table}`,
        table,
      });
    }
    /* c8 ignore stop */
    return await this._captureErrorStack(
      this._intlCon.copyFromRows(table, source, options),
    ).catch((e: DatabaseError) => {
      throw this._handleError(e, `COPY ${table} FROM STDIN (FORMAT binary)`);
    });
  }

  /**
   * Runs a `COPY ... FROM STDIN` and returns a writable stream to send the
   * data into.
   *
   * Use it for data already in the format the statement names: a CSV
   * file, or a binary payload from somewhere else. When the rows are
   * JavaScript values, use `copyFromRows()` instead.
   *
   * Things to know:
   *
   * - What you write is sent as it is. The statement's `FORMAT` decides
   *   how the server reads it.
   * - The stream's `finish` event means the server accepted the copy, not
   *   only that the last byte was written.
   * - Destroying the stream, as `pipeline()` does when the source fails,
   *   cancels the copy and leaves the connection usable.
   *
   * @example
   * ```ts
   * import fs from 'node:fs';
   * import { pipeline } from 'node:stream/promises';
   *
   * const inp = await connection.copyFrom('COPY users FROM STDIN (FORMAT csv)');
   * await pipeline(fs.createReadStream('users.csv'), inp);
   * console.log(inp.rowCount);
   * ```
   *
   * @param sql - The `COPY ... FROM STDIN` statement.
   * @returns A writable stream. Its `rowCount` is the number of rows the
   *   server took, set before `finish`.
   * @throws DatabaseError When the statement itself is refused.
   */
  /* Destroying the stream sends CopyFail, which ends the copy on the
     server and leaves the connection usable. */
  async copyFrom(sql: string): Promise<CopyFromStream> {
    /* c8 ignore start */
    if (this.listenerCount('debug')) {
      this.emit('debug', {
        location: 'Connection.copyFrom',
        connection: this,
        message: `[${this.processID}] copyFrom | ${sql}`,
        sql,
      });
    }
    /* c8 ignore stop */
    if (this.listenerCount('execute')) this.emit('execute', sql);
    return await this._captureErrorStack(this._intlCon.copyFrom(sql)).catch(
      (e: DatabaseError) => {
        throw this._handleError(e, sql);
      },
    );
  }

  /**
   * Prepares a statement on the server and returns it, ready to run many
   * times.
   *
   * You often do not need this: `query()` already prepares and reuses a
   * statement it sees a few times. Use it when you want the statement in
   * hand, for example to run `executeBatch()` over many sets of
   * parameters.
   *
   * Things to know:
   *
   * - The statement belongs to this connection.
   * - Call its `close()` when you are done, to free it on the server.
   *
   * @example
   * ```ts
   * const statement = await connection.prepare(
   *   'insert into tags (name) values ($1)',
   * );
   * try {
   *   for (const name of names) await statement.execute({ params: [name] });
   * } finally {
   *   await statement.close();
   * }
   * ```
   *
   * @param sql - The statement to prepare.
   * @param options - The parameter types and the type map to use.
   * @returns The prepared statement.
   * @throws DatabaseError When the server refuses the statement.
   */
  /* Not async itself, for the reason given on query(). */
  prepare(
    sql: string,
    options?: StatementPrepareOptions,
  ): Promise<PreparedStatement> {
    if (isTraced(tracingChannels.prepare)) {
      const context: PrepareTraceContext = {
        sql,
        paramTypeCount: options?.paramTypes?.length ?? 0,
        connection: this,
      };
      return tracingChannels.prepare.tracePromise(
        () => this._prepare(context.sql, options),
        context,
      );
    }
    return this._prepare(sql, options);
  }

  /**
   * Creates a large object and opens it, for reading and writing unless
   * `mode` says otherwise.
   *
   * A large object holds binary data outside any row. Use it instead of a
   * `bytea` column when the data is big or you want to read and write it
   * a piece at a time. A large object can hold up to 4TB, a `bytea` value
   * about 1GB.
   *
   * Things to know:
   *
   * - Its `oid` identifies it. Store the OID in a row to find it later.
   * - Deleting that row does not delete the data. Call
   *   `unlinkLargeObject()` when it is no longer needed. PostgreSQL's
   *   `vacuumlo` tool finds the ones that were left behind.
   * - A large object can only be used inside a transaction. If none is
   *   open, this starts one and the object's `close()` commits it. A
   *   transaction you opened yourself stays yours to end.
   *
   * @example
   * ```ts
   * import fs from 'node:fs';
   * import { pipeline } from 'node:stream/promises';
   *
   * const lo = await connection.createLargeObject();
   * await pipeline(fs.createReadStream('video.mp4'), lo.writable());
   * await lo.close();
   * await connection.query('insert into videos (data_oid) values ($1)', {
   *   params: [lo.oid],
   * });
   * ```
   *
   * @param mode - How to open it, one of the `LargeObjectMode` constants.
   *   Defaults to `LargeObjectMode.readWrite`.
   * @returns The open large object.
   */
  async createLargeObject(
    mode: number = LargeObjectMode.readWrite,
  ): Promise<LargeObject> {
    const ownsTransaction = await this._beginForLargeObject();
    const created = await this.query('select lo_creat(-1) as oid');
    const oid = Number(created.rows?.[0][0]);
    return this._openLargeObject(oid, mode, ownsTransaction);
  }

  /**
   * Opens an existing large object by its OID, read-only unless `mode`
   * says otherwise.
   *
   * A large object can only be used inside a transaction. If none is open,
   * this starts one and the object's `close()` commits it. A transaction
   * you opened yourself stays yours to end.
   *
   * @example
   * ```ts
   * import fs from 'node:fs';
   * import { pipeline } from 'node:stream/promises';
   *
   * const lo = await connection.openLargeObject(oid);
   * await pipeline(lo.readable(), fs.createWriteStream('video.mp4'));
   * await lo.close();
   * ```
   *
   * @param oid - OID of an existing large object.
   * @param mode - How to open it, one of the `LargeObjectMode` constants.
   *   Defaults to `LargeObjectMode.read`.
   * @returns The open large object.
   */
  async openLargeObject(
    oid: number,
    mode: number = LargeObjectMode.read,
  ): Promise<LargeObject> {
    const ownsTransaction = await this._beginForLargeObject();
    return this._openLargeObject(oid, mode, ownsTransaction);
  }

  /**
   * Deletes a large object and its data.
   *
   * @param oid - OID of the large object to delete.
   */
  async unlinkLargeObject(oid: number): Promise<void> {
    await this.query('select lo_unlink($1)', {
      params: [new BindParam(DataTypeOIDs.oid, oid)],
    });
  }

  /**
   * Asks the server to cancel whatever this connection is running now.
   *
   * Prefer the `signal` option of each query method. It does the same and
   * reports the abort to the right caller.
   *
   * Things to know:
   *
   * - It is a request, not a guarantee. The statement may finish first.
   * - The cancelled call reports the outcome. It rejects with SQLSTATE
   *   57014 if the server cancelled it.
   *
   * @example
   * ```ts
   * const running = connection.query('select pg_sleep(60)');
   * setTimeout(() => connection.cancel(), 1000);
   * await running; // rejects with a DatabaseError, code '57014'
   * ```
   *
   * @example
   * ```ts
   * // The preferred way: the call rejects with the signal's reason (here
   * // a TimeoutError), whose `cause` is the DatabaseError.
   * await connection.query('select pg_sleep(60)', {
   *   signal: AbortSignal.timeout(1000),
   * });
   * ```
   */
  /* The request travels on its own short-lived connection, since a
     backend busy with a query is not reading its own socket. */
  cancel(): Promise<void> {
    return this._intlCon.cancel();
  }

  /**
   * Starts a transaction, or a nested level of one already started with
   * `startTransaction()`.
   *
   * `transaction()` is usually simpler: it commits or rolls back for you.
   * Use this when the commit and the rollback happen in different places.
   *
   * Things to know:
   *
   * - Calls are counted. Only the outermost one sends `BEGIN`, and the
   *   transaction commits once every call has a matching `commit()`.
   * - `rollback()` ends the transaction at any depth.
   * - `options` apply only to the outermost call.
   *
   * @example
   * ```ts
   * await connection.startTransaction({ isolationLevel: 'serializable' });
   * try {
   *   await connection.query('update accounts set balance = balance - 10 where id = 1');
   *   await connection.query('update accounts set balance = balance + 10 where id = 2');
   *   await connection.commit();
   * } catch (e) {
   *   await connection.rollback();
   *   throw e;
   * }
   * ```
   *
   * @param options - Isolation level, read-only and deferrable, sent with
   *   `BEGIN`.
   * @throws TypeError When `options.isolationLevel` is not one PostgreSQL
   *   has.
   * @throws Error When `options` is given on a nested call. The modes belong
   *   to the `BEGIN` that opened the transaction, and a nested call sends
   *   none.
   */
  /* A transaction opened with a raw execute('BEGIN') is not counted, so a
     startTransaction() inside it is the first counted call: options given
     there are ignored rather than refused, and no BEGIN is sent. */
  startTransaction(options?: TransactionOptions): Promise<void> {
    return this._captureErrorStack(this._intlCon.startTransaction(options));
  }

  /**
   * Runs `fn` inside a transaction. Commits when `fn` returns, or rolls back
   * and rethrows when it throws.
   *
   * This is the simplest way to run a transaction. It replaces the
   * try/catch around `startTransaction()`, `commit()` and `rollback()`.
   *
   * Things to know:
   *
   * - `fn` receives this same connection. Statements it runs on it are in
   *   the transaction. Statements on another connection are not.
   * - Called while a transaction is already open, it creates a savepoint
   *   instead. If the inner `fn` fails, only its own work is rolled back.
   *   The error still reaches the outer code, which decides what to do.
   * - `options` are allowed only when no transaction is open yet.
   *
   * @example
   * ```ts
   * const id = await connection.transaction(async tx => {
   *   const r = await tx.query(
   *     'insert into orders (total) values ($1) returning id',
   *     { params: [total] },
   *   );
   *   await tx.query('update stock set n = n - 1 where sku = $1', {
   *     params: [sku],
   *   });
   *   return r.rows![0][0];
   * });
   * ```
   *
   * @param fn - The work to run inside the transaction. It receives this
   *   connection.
   * @param options - Isolation level, read-only and deferrable, for the
   *   `BEGIN`. Only allowed when no transaction is open yet.
   * @returns Whatever `fn` resolved with, once the commit (or the savepoint
   *   release) is done.
   * @throws Error When `options` is given while a transaction is already
   *   open. The inner scope is a savepoint, and the modes belong to the
   *   `BEGIN` that opened the outer one.
   * @throws Whatever `fn` threw, after rolling back. An error from the
   *   rollback itself is dropped so it does not hide the original.
   */
  /* A nested call takes a savepoint rather than sending a second BEGIN.
     A shared BEGIN/ROLLBACK pair would let a failing inner scope take the
     whole outer transaction down with it. */
  async transaction<T>(
    fn: (connection: this) => Promise<T>,
    options?: TransactionOptions,
  ): Promise<T> {
    // A call inside a transaction becomes a savepoint scope, which has
    // no BEGIN to carry modes - see startTransaction(), which refuses
    // them for the same reason rather than applying them to somebody
    // else's transaction.
    if (this._intlCon.inTransaction) {
      if (options)
        throw new Error(
          'transaction() cannot set transaction modes inside a transaction ' +
            'that is already open - the inner scope is a savepoint, and the ' +
            'modes belong to the BEGIN that opened the outer one',
        );
      return await this._savepointScope(fn);
    }
    await this.startTransaction(options);
    try {
      const result = await fn(this);
      await this.commit();
      return result;
    } catch (e) {
      // A rollback that fails in turn must not replace the error that
      // caused it: the connection is already in trouble, and the original
      // is what the caller needs to see.
      await this.rollback().catch(() => undefined);
      throw e;
    }
  }

  /**
   * Commits the current transaction, or closes one nested level of it.
   *
   * While more than one `startTransaction()` call is still unmatched, this
   * only lowers the count and sends nothing. `COMMIT` is sent when the
   * count reaches zero. See `startTransaction()` for an example.
   *
   * @param immediate - Commits right away, ignoring how many nested
   *   `startTransaction()` calls are still unmatched by a `commit()`.
   *   Defaults to `false`.
   */
  commit(immediate?: boolean): Promise<void> {
    return this._captureErrorStack(this._intlCon.commit(immediate));
  }

  /**
   * Rolls back the current transaction.
   *
   * Unlike `commit()`, it is not counted. It ends the whole transaction at
   * once, however many nested `startTransaction()` calls are still open.
   * Later `commit()` calls from those levels have nothing left to commit.
   */
  rollback(): Promise<void> {
    return this._captureErrorStack(this._intlCon.rollback());
  }

  /**
   * Ends the current transaction as a prepared transaction, for two-phase
   * commit.
   *
   * Use it when several databases must commit together or not at all.
   * Prepare the transaction on each of them, then commit each one with
   * `commitPrepared()`, or roll each back with `rollbackPrepared()`.
   *
   * Things to know:
   *
   * - The transaction no longer belongs to this session. It waits under
   *   `name` until `commitPrepared()` or `rollbackPrepared()` finishes it.
   * - That call can run on another connection, in another process, after
   *   this connection is gone.
   * - PostgreSQL ships with `max_prepared_transactions` set to zero, so
   *   this fails until the server is configured for it.
   *
   * @example
   * ```ts
   * await connection.startTransaction();
   * await connection.query(sql`insert into t values (${1})`);
   * await connection.prepareTransaction('tx1');
   * // later, on any connection:
   * await other.commitPrepared('tx1');
   * ```
   *
   * @param name - The name to identify the prepared transaction by.
   */
  prepareTransaction(name: string): Promise<void> {
    return this._captureErrorStack(this._intlCon.prepareTransaction(name));
  }

  /**
   * Commits a transaction that `prepareTransaction()` left waiting, by
   * name.
   *
   * Run it outside any transaction. It works on any connection, not only
   * the one that prepared the transaction. See `prepareTransaction()` for
   * an example.
   *
   * @param name - Name of the previously prepared transaction.
   */
  commitPrepared(name: string): Promise<void> {
    return this._captureErrorStack(this._intlCon.commitPrepared(name));
  }

  /**
   * Rolls back a transaction that `prepareTransaction()` left waiting, by
   * name.
   *
   * Like `commitPrepared()`, it works on any connection.
   *
   * @param name - Name of the previously prepared transaction.
   */
  rollbackPrepared(name: string): Promise<void> {
    return this._captureErrorStack(this._intlCon.rollbackPrepared(name));
  }

  /**
   * Creates a savepoint in the current transaction.
   *
   * Use it to undo part of a transaction without losing the rest:
   * `rollbackToSavepoint()` goes back to it, `releaseSavepoint()` keeps
   * the work. `transaction()` called inside a transaction does this for
   * you.
   *
   * Things to know:
   *
   * - With no transaction open, it starts one first. That transaction is
   *   counted like a `startTransaction()` call, so it still needs its own
   *   `commit()` or `rollback()`.
   * - Calls are counted per name. If a savepoint with this `name` is
   *   already open, this adds a nested level and sends nothing. Each call
   *   needs a matching `releaseSavepoint()`.
   *
   * @example
   * ```ts
   * await connection.startTransaction();
   * await connection.query('insert into orders (id) values (1)');
   * await connection.savepoint('items');
   * try {
   *   await connection.query('insert into order_items (order_id) values (1)');
   *   await connection.releaseSavepoint('items');
   * } catch {
   *   await connection.rollbackToSavepoint('items');
   * }
   * await connection.commit(); // the order is kept either way
   * ```
   *
   * @param name - Name of the savepoint: a letter followed by letters,
   *   digits or underscores.
   * @throws Error When `name` is not a valid savepoint name.
   */
  async savepoint(name: string): Promise<void> {
    if (!this._intlCon.inTransaction) await this._intlCon.startTransaction();
    return this._captureErrorStack(this._intlCon.savepoint(name));
  }

  /**
   * Rolls the current transaction back to a savepoint, discarding
   * everything done since it was created. See `savepoint()` for an
   * example.
   *
   * Unlike `releaseSavepoint()`, it is not counted: it clears every nested
   * level of `name` at once. A `releaseSavepoint(name)` still pending in an
   * outer level then fails, because the server no longer has that
   * savepoint.
   *
   * @param name - Name of the savepoint.
   * @throws Error When `name` is not a valid savepoint name.
   */
  rollbackToSavepoint(name: string): Promise<void> {
    return this._captureErrorStack(this._intlCon.rollbackToSavepoint(name));
  }

  /**
   * Releases a savepoint, keeping the changes made since it was created,
   * or closes one nested level of it. See `savepoint()` for an example.
   *
   * Calls are counted per name, like `savepoint()`. While more than one
   * `savepoint(name)` call is unmatched, this only lowers the count.
   * `RELEASE SAVEPOINT` is sent with the last one.
   *
   * @param name - Name of the savepoint.
   * @param immediate - Releases right away, ignoring how many nested
   *   `savepoint()` calls under this name are still unmatched by a
   *   `releaseSavepoint()`. Defaults to `false`.
   * @throws Error When `name` is not a valid savepoint name.
   */
  releaseSavepoint(name: string, immediate?: boolean): Promise<void> {
    return this._captureErrorStack(
      this._intlCon.releaseSavepoint(name, immediate),
    );
  }

  /**
   * Subscribes to a channel and calls `callback` for each `NOTIFY` sent
   * on it.
   *
   * Use it to react to events other sessions announce with `NOTIFY` or
   * `pg_notify()`. Keep a connection of its own for it: a pooled
   * connection drops its subscriptions when it goes back to the pool.
   *
   * Things to know:
   *
   * - Several callbacks can share a channel. Only the first one sends
   *   `LISTEN` to the server.
   * - The channel can be any name PostgreSQL accepts, up to 63 bytes in
   *   UTF-8.
   * - A name that could be written unquoted is folded to lower case, as
   *   the server does, so `OrderPlaced` and `orderplaced` are the same
   *   channel. Any other name is used exactly as given.
   * - `unListen()` and `unListenAll()` remove the callbacks again.
   *   `close()` removes them all.
   *
   * @example
   * ```ts
   * await connection.listen('order_placed', msg => {
   *   console.log(msg.payload);
   * });
   * // in another session: NOTIFY order_placed, '42'
   * ```
   *
   * @param channel - The channel to subscribe to.
   * @param callback - Called with each notification on it.
   * @throws TypeError When `channel` is empty, contains a NUL character or
   *   is longer than 63 bytes.
   */
  /* This used to test whether ANY channel had a listener rather than
     this one, so a second channel added after the first never had its
     own LISTEN sent and never received anything - verified live, only
     the first channel ever appeared in pg_stat_activity's query text. */
  async listen(channel: string, callback: NotificationCallback) {
    channel = normalizeChannelName(channel);
    if (!this._notificationListeners) {
      this._notificationListeners = new SafeEventEmitter();
      this._intlCon.on('notification', (msg: NotificationMessage) =>
        this._handleNotification(msg),
      );
    }
    const alreadyListening =
      !!this._notificationListeners.listenerCount(channel);
    this._notificationListeners.on(channel, callback);
    if (!alreadyListening)
      await this._captureErrorStack(
        this.query('LISTEN ' + escapeIdentifier(channel)),
      );
  }

  /**
   * Removes every callback on one channel and sends `UNLISTEN` for it.
   *
   * Does nothing when the channel was never listened to. The name is
   * folded to lower case the same way `listen()` folds it.
   *
   * @example
   * ```ts
   * await connection.unListen('order_placed');
   * ```
   *
   * @param channel - The channel to unsubscribe from.
   * @throws TypeError When `channel` is empty, contains a NUL character or
   *   is longer than 63 bytes.
   */
  async unListen(channel: string) {
    channel = normalizeChannelName(channel);
    if (this._notificationListeners?.listenerCount(channel)) {
      this._notificationListeners?.removeAllListeners(channel);
      await this._captureErrorStack(
        this.query('UNLISTEN ' + escapeIdentifier(channel)),
      );
    }
  }

  /**
   * Removes every callback on every channel, with one `UNLISTEN *`. Does
   * nothing when no channel is listened to.
   */
  async unListenAll() {
    if (this._notificationListeners?.eventNames().length) {
      this._notificationListeners.removeAllListeners();
      await this._captureErrorStack(this.query('UNLISTEN *'));
    }
  }

  /**
   * Whether a statement asked for the wire to itself - `pipeline: false`
   * on the call, or on the connection when the call says nothing.
   */
  protected _isExclusive(pipeline: Maybe<boolean>): boolean {
    return pipeline != null
      ? !pipeline
      : this._intlCon.config.pipeline === false;
  }

  protected async _runExecute(
    sql: string,
    options?: ScriptExecuteOptions,
  ): Promise<ScriptResult> {
    if (this.listenerCount('execute')) this.emit('execute', sql, options);
    let release = this._intlCon.enterWire(this._isExclusive(options?.pipeline));
    if (typeof release !== 'function') release = await release;
    try {
      return await withAbortSignal(
        options?.signal,
        () => this._intlCon.cancel(),
        () =>
          this._captureErrorStack(
            this._intlCon.execute(sql, options),
            this.execute,
            options?.asyncErrorHandling,
          ).catch((e: DatabaseError) => {
            throw this._handleError(e, sql);
          }),
      );
    } finally {
      release();
    }
  }

  protected async _runQuery(
    sql: string,
    options?: QueryOptions,
  ): Promise<QueryResult> {
    this._intlCon.assertConnected();
    /* c8 ignore start */
    if (this.listenerCount('debug')) {
      this.emit('debug', {
        location: 'Connection.query',
        connection: this,
        message: `[${this.processID}] query | ${sql}`,
        sql,
      });
    }
    /* c8 ignore stop */
    if (this.listenerCount('query')) this.emit('query', sql, options);
    let release = this._intlCon.enterWire(this._isExclusive(options?.pipeline));
    if (typeof release !== 'function') release = await release;
    try {
      return await withAbortSignal(
        options?.signal,
        () => this._intlCon.cancel(),
        () => this._query(sql, options),
      );
    } finally {
      release();
    }
  }

  protected async _query(
    sql: string,
    options?: QueryOptions,
  ): Promise<QueryResult> {
    // Only the type map, not withDefaults(): the parameter types are
    // decided here, before the options are merged, and merging them here
    // would change what the merge means - a fetchAsString list that came
    // from the connection deliberately takes a cheaper route than one
    // named on the call.
    const typeMap = this._intlCon.resolveTypeMap(options);
    const paramTypes: Maybe<OID[]> = options?.params?.map(prm =>
      prm instanceof BindParam
        ? prm.oid
        : // A Date and a string go out with no declared type, so the
          // server resolves each from where it lands - neither can say
          // what it is, and naming a type for them is what made a `Date`
          // move by the client's offset and a string unusable anywhere a
          // `varchar` is not what the context wanted. See
          // `isUnspecifiedParam()` for what that costs. The text they go
          // out as is written in getBindMessage().
          isUnspecifiedParam(prm)
          ? 0
          : // A non-integer is declared numeric rather than the float8
            // its value suggests - see `needsNumericParam()` for the
            // cast that makes the difference, and what it costs.
            needsNumericParam(prm)
            ? DataTypeOIDs.numeric
            : typeMap.determine(prm),
    );

    // A money parameter is written as an int64 of minor units, so the
    // scale has to be known before the Bind goes out - the probe fired
    // at connect answers in time for every result, but not necessarily
    // for the encode of the very first statement.
    if (
      paramTypes &&
      (paramTypes.includes(DataTypeOIDs.money) ||
        paramTypes.includes(DataTypeOIDs._money))
    )
      await this._intlCon.ensureMoneyFormat();

    const effectiveAutoCommit =
      options?.autoCommit != null
        ? options.autoCommit
        : this._intlCon.config.autoCommit;
    // An open transaction takes this path too: queryCached() puts the
    // rollbackOnError savepoint in the statement's own round trip rather
    // than leaving it to the prepare()/execute()/close() route below. The
    // one thing it cannot express is an explicit autoCommit:true while a
    // transaction is open - "commit once this statement is done" - which
    // stays with PreparedStatement's own wrapper.
    if (
      !options?.cursor &&
      effectiveAutoCommit !== false &&
      !(options?.autoCommit === true && this._intlCon.inTransaction)
    ) {
      const params: Maybe<Maybe<OID>[]> = options?.params?.map(prm =>
        prm instanceof BindParam ? prm.value : prm,
      );
      return await this._captureErrorStack(
        this._intlCon.queryCached(sql, paramTypes, params, options || {}),
        this.query,
        options?.asyncErrorHandling,
      ).catch((e: DatabaseError) => {
        throw this._handleError(e, sql);
      });
    }

    const statement = await this._prepare(sql, { paramTypes, typeMap }).catch(
      (e: DatabaseError) => {
        throw this._handleError(e, sql);
      },
    );
    try {
      const params: Maybe<Maybe<OID>[]> = options?.params?.map(prm =>
        prm instanceof BindParam ? prm.value : prm,
      );
      return await this._captureErrorStack(
        runStatement(statement, { ...options, params }),
        this.query,
        options?.asyncErrorHandling,
      );
    } finally {
      await statement.close();
    }
  }

  /** pipeline() after its arguments are checked, without the tracing. */
  protected async _runPipeline(
    normalized: { sql: string; params?: any[]; paramTypes?: Maybe<OID>[] }[],
    options: QueryOptions,
  ): Promise<QueryResult[]> {
    return await this._captureErrorStack(
      this._intlCon.executePipeline(normalized, options),
    ).catch((e: DatabaseError) => {
      // Name the statement the server actually rejected, not the first
      // one - the error is otherwise attributed to whichever SQL happens
      // to be handy, which in a pipeline is the wrong statement.
      const i = e.failedIndex;
      throw this._handleError(
        e,
        i != null && normalized[i] ? normalized[i].sql : normalized[0].sql,
      );
    });
  }

  /**
   * prepare() without the tracing, for the statement query() prepares
   * for itself, which is published as the query alone.
   */
  protected async _prepare(
    sql: string,
    options?: StatementPrepareOptions,
  ): Promise<PreparedStatement> {
    /* c8 ignore start */
    if (this.listenerCount('debug')) {
      this.emit('debug', {
        location: 'Connection.prepare',
        connection: this,
        message: `[${this.processID}] prepare | ${sql}`,
        sql,
      });
    }
    /* c8 ignore stop */
    return await this._captureErrorStack(
      PreparedStatement.prepare(this, sql, options),
    );
  }

  /**
   * A large object's descriptor is only valid inside the transaction that
   * opened it. One is started here when there is none, and reported so that
   * close() commits only what it started - a transaction the caller opened
   * stays theirs. Mirrors what savepoint() already does.
   */
  protected async _beginForLargeObject(): Promise<boolean> {
    if (this.inTransaction) return false;
    await this.startTransaction();
    return true;
  }

  protected async _openLargeObject(
    oid: number,
    mode: number,
    ownsTransaction: boolean,
  ): Promise<LargeObject> {
    const opened = await this.query('select lo_open($1, $2) as fd', {
      params: [
        new BindParam(DataTypeOIDs.oid, oid),
        new BindParam(DataTypeOIDs.int4, mode),
      ],
    });
    return new LargeObject(
      this,
      oid,
      Number(opened.rows?.[0][0]),
      ownsTransaction,
    );
  }

  protected _handleNotification(msg: NotificationMessage) {
    // Deliberately no `this.emit('notification', msg)` here:
    // IntlConnection.emit() re-emits every event on its owner, which is
    // this Connection, so the raw event has already been delivered by the
    // time this runs. Emitting it again fired 'notification' twice for one
    // NOTIFY - but only once listen() had been called, since that is what
    // installs this handler, so the same listener saw one event or two
    // depending on whether anything else had subscribed.
    this._notificationListeners?.emit(msg.channel, msg);
  }

  /**
   * @param logout - See `close()`.
   * @param force - Whether to close with queries still running, rather than
   *   wait for them, when the connection would go back to a pool.
   * @param listening - Whether `listen()` subscriptions were open.
   */
  /* A ROLLBACK goes out behind the queries already running, so with one of
     those it would wait for as long as they do - for good, on a network that
     dropped. Closing ends the transaction without it: the server rolls back
     when the session goes. */
  protected async _close(
    logout?: boolean,
    force?: boolean,
    listening?: boolean,
  ): Promise<void> {
    let drop = !!logout;
    if (this.inTransaction) {
      if (!this._intlCon.refCount)
        drop = !(await this._intlCon.rollbackOrGiveUp()) || drop;
      else if (force || !this._pool) drop = true;
      else await this.rollback();
    }
    // Only a connection that lives on has subscriptions left to drop. After
    // the rollback, which would have undone an UNLISTEN sent before it.
    if (listening && this._pool && !drop) {
      if (!this._intlCon.refCount)
        drop = !(await this._intlCon.unlistenOrGiveUp());
      else if (force) drop = true;
      else await this._captureErrorStack(this._intlCon.execute('UNLISTEN *'));
    }
    if (drop) {
      // A pooled connection closes too: the pool sees the socket go and
      // drops it. With `logout`, the session it would be returned to has
      // ended; otherwise it still has a transaction open.
      await this._captureErrorStack(this._intlCon.close(logout));
    } else if (this._pool) {
      await this._captureErrorStack(this._pool.release(this));
      this.emit('release');
    } else await this._captureErrorStack(this._intlCon.close());
    this._closing = false;
  }

  /**
   * Adds the source excerpt the server's `position` points at to
   * `message`, so an error reads in a terminal without the caller doing
   * anything. `err.serverMessage` keeps the undecorated text for
   * anything that parses it.
   */
  protected _handleError(err: DatabaseError, script: string): DatabaseError {
    if (err.position != null) {
      const i1 = script.lastIndexOf('\n', err.position - 1) + 1;
      err.lineNr = [...script.substring(0, i1).matchAll(/\n/g)].length + 1;
      err.colNr = err.position - i1;
      const lines = script.split('\n');
      err.line = lines[err.lineNr - 1];
      err.message += `\n    at line ${err.lineNr} column ${err.colNr}`;
      if (err.lineNr > 1)
        err.message += `\n${String(err.lineNr - 1).padStart(3)}| ${lines[err.lineNr - 2]}`;
      err.message += `\n${String(err.lineNr).padStart(3)}| ${err.line}\n    .${'-'.repeat(Math.max(err.colNr - 1, 0))}^`;
    }
    updateErrorMessage(err, err.message);
    return err;
  }

  /**
   * The nested half of transaction(): a savepoint of its own, released on
   * success and rolled back to on failure.
   *
   * The `inTransaction` checks are re-read rather than assumed - `fn` is
   * free to commit or roll back the outer transaction itself, and there is
   * no savepoint left to release once it has.
   */
  private async _savepointScope<T>(
    fn: (connection: this) => Promise<T>,
  ): Promise<T> {
    const name = 'txscope' + ++transactionScopeCounter;
    const intlCon = this._intlCon;
    const run = (sql: string) => intlCon.execute(sql);
    await this._captureErrorStack(
      intlCon.traceCommand('SAVEPOINT', 'SAVEPOINT ' + name, run),
    );
    try {
      const result = await fn(this);
      if (intlCon.inTransaction)
        await intlCon.traceCommand(
          'RELEASE SAVEPOINT',
          'RELEASE SAVEPOINT ' + name,
          run,
        );
      return result;
    } catch (e) {
      if (intlCon.inTransaction) {
        await intlCon
          .traceCommand(
            'ROLLBACK TO SAVEPOINT',
            'ROLLBACK TO SAVEPOINT ' + name + '; RELEASE SAVEPOINT ' + name,
            run,
          )
          .catch(() => undefined);
      }
      throw e;
    }
  }

  /**
   * Remembers where a call came from, so the error it may reject with points
   * at the caller instead of at an internal async frame.
   *
   * `entry` is the public method to cut the trace at: everything from it
   * inwards is this library's own plumbing and is dropped, which matters
   * because the captured depth is deliberately small - spending four of five
   * frames on our own call chain would leave one for the caller, and any
   * helper of theirs would push the real call site off the end.
   *
   * Skippable via `asyncErrorHandling: false` - capturing costs a real,
   * measurable slice of CPU time once many calls are in flight at once
   * (a pipelined burst on one connection), where it has to compete with
   * every other call for the same core instead of hiding behind network
   * wait the way it does for a single sequential call.
   *
   * `asyncErrorHandling` is the per-call override (execute()/query()'s own
   * option of the same name); when omitted, the connection's own
   * `DatabaseConnectionParams.asyncErrorHandling` decides.
   *
   * Not `async` itself, deliberately: every branch below already returns a
   * promise directly (`promise` itself, or `promise.catch(...)`'s own
   * derived one) with no `await` in between, so there is nothing here that
   * needs the function to be a coroutine. Marking it `async` anyway would
   * still be correct, but the spec requires wrapping whatever an async
   * function returns through a promise-resolve step, a genuine extra
   * microtask tick on top of the one `promise`/`.catch()` already goes
   * through - paid on every single query this wraps, disabled or not.
   */
  protected _captureErrorStack<T>(
    promise: Promise<T>,
    entry?: (...args: any[]) => any,
    asyncErrorHandling?: boolean,
  ): Promise<T> {
    const enabled =
      asyncErrorHandling ?? this._intlCon.config.asyncErrorHandling ?? true;
    if (!enabled) return promise;

    const stackHolder: { stack?: string } = {};
    const originalStackTraceLimit = Error.stackTraceLimit;
    Error.stackTraceLimit = CAPTURE_STACK_TRACE_LIMIT;
    Error.captureStackTrace(stackHolder, entry || this._captureErrorStack);
    Error.stackTraceLimit = originalStackTraceLimit;
    return promise.catch(e => {
      const stack = stackHolder.stack;
      if (e instanceof Error && stack) {
        if (e.stack && stack) {
          e.stack =
            e.stack.substring(0, e.stack.indexOf('\n')) +
            '\n' +
            stack.split('\n').slice(1).join('\n');
        }
      }
      throw e;
    });
  }

  /**
   * Calls `close()`, so a `Connection` can be declared with `await using`
   * and is closed when the scope ends.
   */
  [Symbol.asyncDispose](): Promise<void> {
    return this.close();
  }

  /**
   * A standalone connection that was up lost its socket. The loss is handed
   * to the `reconnect` hook, when the configuration has one.
   */
  protected _handleLost(reason: ConnectionLostError): void {
    const hook = this.config.reconnect;
    if (!hook || reason.sessionEnded || this._closing || this._reconnecting)
      return;
    const run: ReconnectRun = { cancelled: false };
    this._reconnecting = run;
    this._reconnect(hook, run, reason, this._intlCon.inTransaction).finally(
      () => {
        if (this._reconnecting === run) this._reconnecting = undefined;
      },
    );
  }

  /**
   * Asks the hook, waits, and opens the connection again, until the hook
   * returns `false`, a try succeeds or `close()` stops it.
   */
  /* `listen()` subscriptions are sent again before `reconnect` fires,
     since a listener waiting for notifications is the main thing a long
     lived connection is kept for. The callbacks stay registered across the
     loss; only the server forgot them. */
  protected async _reconnect(
    hook: ReconnectHook,
    run: ReconnectRun,
    error: Error,
    inTransaction: boolean,
  ): Promise<void> {
    // The loss is reported on 'error' and then on 'close'; the hook runs
    // after both.
    await Promise.resolve();
    let attempt = 0;
    for (;;) {
      attempt++;
      let delay: number | false;
      try {
        delay = await hook({ attempt, error, inTransaction });
      } catch {
        // A hook that throws leaves the connection closed, as false does.
        return;
      }
      if (delay === false || run.cancelled) return;
      const ms = delay;
      await new Promise<void>(resolve => {
        run.wake = resolve;
        run.timer = setTimeout(resolve, ms);
      });
      if (run.cancelled || this.state !== ConnectionState.CLOSED) return;
      try {
        await this._intlCon.connect();
        /* A close() during the try rejects it, and the catch returns. One
           from a 'ready' listener comes after the login, so it is caught
           here. */
        if (run.cancelled) return;
        const channels = this._notificationListeners?.eventNames() || [];
        for (const channel of channels)
          await this.query('LISTEN ' + escapeIdentifier(channel as string));
      } catch (e) {
        error = e as Error;
        // LISTEN failed on a connection that is up: close it and try anew.
        if (this.state !== ConnectionState.CLOSED)
          await this._intlCon.close().catch(() => undefined);
        if (run.cancelled) return;
        continue;
      }
      this.emit('reconnect', { attempt });
      return;
    }
  }

  /** Stops a reconnect under way, including the wait before a try. */
  protected _stopReconnect(): void {
    const run = this._reconnecting;
    if (!run) return;
    this._reconnecting = undefined;
    run.cancelled = true;
    if (run.timer) clearTimeout(run.timer);
    run.wake?.();
  }
}

/** A reconnect under way, and how `close()` stops it. */
interface ReconnectRun {
  cancelled: boolean;
  timer?: ReturnType<typeof setTimeout>;
  wake?: () => void;
}
