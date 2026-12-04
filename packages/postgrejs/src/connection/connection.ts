import { updateErrorMessage } from '@jsopen/objects';
import { ConnectionState, DataTypeOIDs } from '../constants.js';
import type {
  CopyFromRowsOptions,
  CopyFromRowsResult,
} from '../interfaces/copy-from-rows-options.js';
import type { ConnectionConfiguration } from '../interfaces/database-connection-params.js';
import type { FunctionCallOptions } from '../interfaces/function-call-options.js';
import type { FunctionCallResult } from '../interfaces/function-call-result.js';
import type { PipelineRequest } from '../interfaces/pipeline-request.js';
import type { QueryOptions } from '../interfaces/query-options.js';
import type { QueryResult } from '../interfaces/query-result.js';
import type { ScriptExecuteOptions } from '../interfaces/script-execute-options.js';
import type { ScriptResult } from '../interfaces/script-result.js';
import type { StatementPrepareOptions } from '../interfaces/statement-prepare-options.js';
import type { TransactionOptions } from '../interfaces/transaction-options.js';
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
 * One session on one server.
 *
 * Built either from a configuration object, a connection string, or
 * nothing at all - in which case the environment answers for it, the
 * same variables `psql` reads (`PGHOST`, `PGDATABASE`, `PGUSER`, and the
 * rest). `connect()` opens it and `close()` ends it; a connection taken
 * from a `Pool` returns there instead.
 *
 * ```ts
 * const connection = new Connection('postgres://localhost/mydb');
 * await connection.connect();
 * const result = await connection.query('select * from customers where id = $1', {
 *   params: [42],
 * });
 * await connection.close();
 * ```
 *
 * `await using` closes it at the end of the scope, and every query
 * method accepts an `AbortSignal`.
 *
 * Events:
 *
 * - `connecting` `()` - the connection has started opening its socket.
 * - `ready` `()` - start-up is done, including the `search_path` and
 *   `timezone` statements the configuration asks for. Fires once per
 *   `connect()`.
 * - `close` `(reason?: ConnectionLostError)` - the socket has closed.
 *   `reason` is present only when it closed on its own (the backend was
 *   terminated, a failover, a network fault), never after `close()`. A
 *   query that was running rejects with the same object, so a handler can
 *   pair the two by identity.
 * - `terminate` `()` - `close(terminateWait)` forced the socket closed
 *   because active queries did not finish within `terminateWait` ms.
 * - `release` `()` - a pooled connection went back to its `Pool` on
 *   `close()`. Never fires on a standalone connection.
 * - `error` `(err: ConnectionLostError)` - the socket of a connection that
 *   was up closed on its own; `err.code` is always `'08006'`. Fires before
 *   `close`, with the same object, and is the only report when no query was
 *   running. Safe to leave unhandled: an `error` nobody listens for is
 *   dropped rather than thrown. A failed `connect()` rejects instead.
 * - `notice` `(msg: DatabaseError)` - each NoticeResponse the server sends
 *   (`RAISE NOTICE`, "does not exist, skipping"), whether a statement is
 *   running or not. It never rejects or changes the running call.
 * - `notification` `(msg: NotificationMessage)` - a `NOTIFY` on a channel
 *   this connection listens to.
 * - `execute` `(sql: string, options?: ScriptExecuteOptions)` - right before
 *   `execute()`, `copyTo()` or `copyFrom()` sends its SQL. The copy methods
 *   pass no options.
 * - `query` `(sql: string, options?: QueryOptions)` - right before `query()`
 *   sends its SQL.
 * - `debug` `(event: { location: string; message: string; sql?: string })` -
 *   internal tracing, built only while a listener is attached. The payload
 *   always has `location` and `message`, sometimes `sql`, and may carry
 *   other fields.
 */
export class Connection extends SafeEventEmitter implements AsyncDisposable {
  protected _pool?: Pool;
  protected _intlCon: IntlConnection;
  protected _notificationListeners?: SafeEventEmitter;
  protected _closing = false;

  /**
   * Used by `Pool` to hand out its connections; application code does not
   * call this overload.
   *
   * @param pool - The pool this connection belongs to.
   * @param intlCon - The internals it is a handle on.
   */
  constructor(pool: Pool, intlCon: IntlConnection);
  /**
   * @param config - How to reach the server - an object, a connection
   * string, or nothing to take it all from the environment.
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
    }
    this._intlCon.owner = this;
  }

  /**
   * Returns configuration object
   */
  get config(): ConnectionConfiguration {
    return this._intlCon.config;
  }

  /**
   * Returns true if the connection is in a transaction
   */
  get inTransaction(): boolean {
    return this._intlCon.inTransaction;
  }

  /**
   * Returns the current state of the connection
   */
  get state(): ConnectionState {
    return this._intlCon.state;
  }

  /**
   * Returns processId of the current session
   */
  get processID(): Maybe<number> {
    return this._intlCon.processID;
  }

  /**
   * The host this connection reached. With several `hosts` configured it
   * is the one the connection ended up on, which `config.host` does not
   * say. Undefined before the connection is opened.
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
   * The run-time parameters the server reported for this session with
   * ParameterStatus messages, by name: `server_version`, `TimeZone`,
   * `client_encoding` and the like. The server sends an update whenever
   * one of them changes, and this record follows it.
   */
  get sessionParameters(): Record<string, string> {
    return this._intlCon.sessionParameters;
  }

  /**
   * The server's NegotiateProtocolVersion reply, if it sent one during
   * connect() - undefined means the server fully recognized everything
   * this client's startup packet asked for (protocol minor version, any
   * `_pq_.*` options). Present only when the server is older/stricter
   * than what was requested, or didn't recognize one of the options -
   * check it after connect() if a feature gated behind such an option
   * doesn't seem to have taken effect.
   */
  get protocolNegotiation(): Maybe<Protocol.NegotiateProtocolVersionMessage> {
    return this._intlCon.protocolNegotiation;
  }

  /**
   * The secret key the server issued for this session, which `cancel()`
   * sends back along with {@link Connection.processID} to identify it.
   * 4 bytes by default, up to 256 bytes with `longCancelKey`. Undefined
   * before the connection is opened.
   *
   * A `Buffer` since 3.1.0, when variable-length keys came in; it was a
   * `number` before that.
   */
  get secretKey(): Maybe<Buffer> {
    return this._intlCon.secretKey;
  }

  /**
   * How many queries this connection is running right now.
   *
   * More than one only when they were pipelined; a connection answers
   * them in order either way.
   */
  get runningQueryCount(): number {
    return this._intlCon.runningQueryCount;
  }

  /**
   * Connects to the server
   */
  async connect(): Promise<void> {
    await this._captureErrorStack(this._intlCon.connect());
    if (this.state === ConnectionState.READY) this._closing = false;
  }

  /**
   * Closes the connection. A connection taken from a `Pool` goes back to
   * the pool instead, keeping its socket, and emits `release`.
   *
   * Either way it first drops every `listen()` subscription and rolls back
   * a transaction that is still open. Calling it on a connection that is
   * already closed or closing does nothing.
   *
   * With queries still running and `terminateWait` above zero, it waits up
   * to that long for them to finish; if they have not by then, it emits
   * `terminate` and closes regardless. Without `terminateWait` it does not
   * wait.
   *
   * @param terminateWait - How long to wait for running queries, in ms.
   */
  async close(terminateWait?: number): Promise<void> {
    this._notificationListeners?.removeAllListeners();
    if (this.state === ConnectionState.CLOSED || this._closing) return;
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
              this._close().then(resolve).catch(reject);
            }
          }, 50);
        }),
      );
    }
    await this._close();
  }

  /**
   * Executes single or multiple SQL scripts using Simple Query protocol.
   *
   * @param sql - The script, or one built with the `sql` tag. A tagged
   *   statement has its parameters written into the text as literals,
   *   since the Simple Query protocol carries no separate parameters.
   * @param options - Execute options
   * @returns One result per statement in the script.
   * @throws TypeError When a value in a tagged statement has no text
   *   encoding to write it as a literal; `query()` can send it instead.
   * @throws DatabaseError When the server refuses a statement.
   */
  /* Not async itself, for the reason given on query(). */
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
   * The legacy Function Call sub-protocol - calls a function by OID
   * directly, bypassing SQL entirely. Superseded by `SELECT func(...)`
   * over the Simple/Extended Query protocols (what `execute()`/`query()`
   * use, and what every current PostgreSQL client uses exclusively) -
   * kept only for wire-protocol completeness. Arguments and the result
   * travel as raw wire-format bytes, not JS values: the caller is
   * responsible for encoding/decoding them (see a `DataType`'s own
   * `encodeBinary`/`decodeBinary` for the format a given OID expects).
   *
   * @param functionId - OID of the function to call
   * @param args - Each argument's own already-encoded wire bytes, or
   *   `null` for SQL NULL
   * @param options - The format of the arguments and of the result, and a
   *   signal to cancel the call with.
   * @returns The function's result, still in wire format.
   */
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
   * Parameters are sent separately from the SQL - `$1`, `$2` and so on -
   * so nothing has to be escaped into the text. A statement seen a few
   * times is prepared and reused on this connection without being asked
   * for, and `cursor: true` returns a `Cursor` instead of the rows.
   *
   * ```ts
   * const result = await connection.query(
   *   'select id, name from customers where city = $1',
   *   { params: ['Berlin'], objectRows: true },
   * );
   * result.rows; // [{ id: 1, name: '...' }, ...]
   * ```
   *
   * A statement built with the `sql` tag carries its own parameters and
   * is passed on its own.
   *
   * @param sql - The statement, or one built with the `sql` tag.
   * @param options - Parameters, row shape, type mapping, cursor, signal.
   * @returns The rows, the command tag, and what the columns were.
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
   * Runs a `COPY ... TO STDOUT` and returns its output as a stream of the
   * raw bytes the server sends - text, CSV or binary, whichever the
   * statement asked for. Nothing is decoded and nothing is copied.
   *
   * Resolves as soon as the server accepts the copy, so a large export is
   * never held in memory; a consumer that falls behind pauses the socket
   * rather than buffering. `rowCount` is set before the stream ends.
   *
   * ```ts
   * const out = await connection.copyTo(`COPY users TO STDOUT (FORMAT csv)`);
   * await pipeline(out, fs.createWriteStream('users.csv'));
   * console.log(out.rowCount);
   * ```
   *
   * The stream must be consumed or destroyed: until the copy finishes the
   * connection is still mid-statement.
   *
   * @param sql - A COPY ... TO STDOUT statement
   */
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
   * Runs several different statements in one round trip: every
   * Parse/Bind/Describe/Execute goes out before any response is waited
   * for, and a single Sync closes the lot.
   *
   * ```ts
   * const [renamed, , total] = await connection.pipeline([
   *   sql`update users set name = ${name} where id = ${id}`,
   *   sql`insert into audit(msg) values (${msg})`,
   *   sql`select count(*)::int as n from users`,
   * ]);
   * renamed.rowsAffected;  // 1
   * total.rows?.[0];       // [42]
   * ```
   *
   * The counterpart to `PreparedStatement.executeBatch()`, which runs one
   * statement over many parameter sets; this runs many statements once
   * each. Twenty statements measured 2.3ms against 5.0ms for the same
   * calls through `Promise.all()`, which PostgreJS already pipelines -
   * what the single Sync removes is the server finishing an implicit
   * transaction and answering ReadyForQuery twenty times over, which is
   * why socket reads drop from twenty to one.
   *
   * Three things follow from that framing rather than from choices made
   * above it:
   *
   * - **One transaction.** Unless an explicit transaction is already open,
   *   the statements commit or roll back together.
   * - **A failing statement stops the rest.** PostgreSQL discards
   *   everything between an error and the Sync, so statements after a
   *   rejected one never run. The error carries `failedIndex`.
   * - **No statement can see another's results.** They are all sent before
   *   any reply arrives, so anything conditional on an earlier result
   *   belongs in a separate call rather than here.
   *
   * Results map to statements by position. Statements that return rows get
   * them decoded as `query()` would, `rowDecoder` included; `fetchCount`
   * does not apply, since a portal suspended mid-pipeline would break that
   * mapping. An empty array resolves to an empty array without touching
   * the server.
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
   * Bulk-loads rows into a table over `COPY ... FROM STDIN`, in
   * PostgreSQL's binary format.
   *
   * The fastest way to write many rows: one statement carrying a stream
   * of them, instead of an INSERT or a bind per row. Values are encoded
   * from their JavaScript types against the table's own columns, so
   * nothing has to be formatted by the caller.
   *
   * ```ts
   * await connection.copyFromRows('customers', [
   *   [1, 'Ada', new Date()],
   *   [2, 'Grace', new Date()],
   * ]);
   * ```
   *
   * Rows may be positional arrays or objects read by column name. `source`
   * can be an array, any iterable, an async iterable or a `Readable`, so a
   * file far larger than memory streams straight in:
   *
   * ```ts
   * await connection.copyFromRows('users', (async function* () {
   *   for await (const { value } of jsonRows) yield [value.id, value.name];
   * })(), { columns: ['id', 'name'] });
   * ```
   *
   * Rows are pulled, not pushed: the source is asked for the next row only
   * once the previous chunk has reached the socket, so a slow server pauses
   * the loop instead of growing a queue.
   *
   * Column types are read from the server (one round trip) unless
   * `columnTypes` supplies them. They have to be exact, since binary COPY
   * does no conversion; a column whose type has no binary encoder is
   * rejected before any row is sent.
   *
   * A value its column's type cannot encode (`'abc'` for an integer
   * column) aborts the copy by default, naming the row and column.
   * `onInvalidValue` can null the value or drop the row instead, and the
   * result counts how often that happened. NaN and Infinity in a float or
   * numeric column are not invalid: PostgreSQL stores them as values
   * distinct from NULL, so they go through untouched.
   *
   * `copyFrom()` remains the way to send an already-formatted text or CSV
   * payload.
   *
   * @param table - The destination table, optionally schema-qualified.
   * @param source - The rows to load.
   * @param options - The columns and their types, the type map to encode
   *   with, the chunk size in bytes, and what to do with an invalid value.
   * @returns How many rows the server took, and how many rows were skipped
   *   or values nulled under `onInvalidValue`.
   * @throws Error When a value cannot be encoded and `onInvalidValue` is
   *   `'throw'`, or a column's type has no binary encoder. The copy is
   *   abandoned and the connection stays usable.
   * @throws DatabaseError When the server refuses the statement or a row,
   *   which ends the copy.
   */
  /* Binary is both faster and cheaper to produce than text: 200,000 rows of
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
   * Opens a `COPY ... FROM STDIN` and hands back the stream to write it
   * into, for a payload the caller formats itself.
   *
   * `copyFromRows()` is the one to reach for when the rows are
   * JavaScript values; this is for bytes already in the format the
   * statement names - CSV a caller produced, or a binary payload from
   * somewhere else.
   *
   * Whatever is written is forwarded verbatim, so the statement's own
   * FORMAT decides the encoding.
   *
   * ```ts
   * const inp = await connection.copyFrom('COPY users FROM STDIN (FORMAT csv)');
   * await pipeline(fs.createReadStream('users.csv'), inp);
   * console.log(inp.rowCount);
   * ```
   *
   * The stream's `finish` event means the server accepted the copy, not
   * merely that the last byte was written. If the source fails,
   * `pipeline()` destroys the stream, which sends CopyFail and leaves the
   * connection usable.
   *
   * @param sql - The `COPY ... FROM STDIN` statement.
   * @returns A writable stream. Its `rowCount` is the number of rows the
   *   server took, set before `finish`.
   * @throws DatabaseError When the statement itself is refused.
   */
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
   * Creates a PreparedStatement instance
   * @param sql - SQL script that will be executed
   * @param options - Options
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
   * A large object holds binary data outside any row, reachable a piece at
   * a time instead of whole the way a `bytea` column is - which is what it
   * is for, along with a 4TB ceiling rather than roughly 1GB.
   *
   * ```ts
   * const lo = await connection.createLargeObject();
   * await pipeline(fs.createReadStream('video.mp4'), lo.writable());
   * await lo.close();
   * await table.insert({ videoOid: lo.oid });
   * ```
   *
   * Nothing links the object to the row that names it: dropping the row
   * leaves the data behind, so unlinkLargeObject() has to be called when it
   * is no longer wanted. PostgreSQL ships `vacuumlo` for finding the ones
   * that were not.
   *
   * A large object can only be used inside a transaction. If the connection
   * is not in one, this starts one, and the returned object's `close()`
   * commits it; a transaction the caller already opened stays the
   * caller's to end.
   *
   * @param mode - How to open it, one of the `LargeObjectMode` constants.
   *   Defaults to `LargeObjectMode.readWrite`.
   * @returns The open large object; its `oid` identifies it from then on.
   */
  async createLargeObject(
    mode = LargeObjectMode.readWrite,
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
   * A large object can only be used inside a transaction. If the connection
   * is not in one, this starts one, and the returned object's `close()`
   * commits it; a transaction the caller already opened stays the
   * caller's to end.
   *
   * @param oid - OID of an existing large object.
   * @param mode - How to open it, one of the `LargeObjectMode` constants.
   *   Defaults to `LargeObjectMode.read`.
   * @returns The open large object.
   */
  async openLargeObject(
    oid: number,
    mode = LargeObjectMode.read,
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
   * Asks the server to cancel whatever this connection is currently running.
   *
   * Travels on its own short-lived connection, since a backend busy with a
   * query is not reading its own socket. It is a request, not a guarantee -
   * the statement may finish first - and the cancelled call reports the
   * outcome itself, rejecting with SQLSTATE 57014 if the server acted on it.
   * Prefer the per-call `signal` option, which does this and reports the
   * abort to the right caller.
   */
  cancel(): Promise<void> {
    return this._intlCon.cancel();
  }

  /**
   * Starts a transaction or, if this connection already started one with
   * `startTransaction()`, marks a nested level of it.
   *
   * Calls are counted: only the outermost one sends `BEGIN`, and the
   * transaction commits once every call has a matching `commit()`.
   * `rollback()` ends it at any depth.
   *
   * @param options - Isolation level, read-only and deferrable, sent on the
   *   `BEGIN` itself.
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
   * Runs `fn` inside a transaction and commits when it returns, or rolls
   * back and rethrows when it throws - the try/catch every caller of
   * startTransaction()/commit()/rollback() ends up writing by hand.
   *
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
   * A call made while a transaction is already open becomes a savepoint
   * rather than a second BEGIN, so an inner scope that fails rolls back
   * its own work and leaves the outer transaction to decide what to do -
   * instead of taking everything down with it, which is what a shared
   * BEGIN/ROLLBACK pair would do.
   *
   * `fn` is handed this same connection: every statement it runs on it is
   * inside the transaction, and one it runs on another connection is not.
   *
   * @param fn - The work to run inside the transaction. It receives this
   *   connection.
   * @param options - Isolation level, read-only and deferrable, for the
   *   `BEGIN`. Only allowed when no transaction is open yet.
   * @returns Whatever `fn` resolved with, once the commit (or the savepoint
   *   release) is done.
   * @throws Error When `options` is given while a transaction is already
   *   open: the inner scope is a savepoint, and the modes belong to the
   *   `BEGIN` that opened the outer one.
   * @throws Whatever `fn` threw, after rolling back. An error from the
   *   rollback itself is dropped so it does not hide the original.
   */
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
   * Commits the current transaction, or unwinds one nesting level of it.
   *
   * While more than one `startTransaction()` call is still unmatched, this
   * only lowers the count and sends nothing. `COMMIT` goes out when the
   * count reaches zero.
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
   * Not counted the way `commit()` is: it ends the whole transaction at
   * once, however many nested `startTransaction()` calls are still open,
   * and later `commit()` calls from those levels have nothing left to
   * commit.
   */
  rollback(): Promise<void> {
    return this._captureErrorStack(this._intlCon.rollback());
  }

  /**
   * Ends the current transaction as a prepared one, for two-phase commit.
   *
   * The transaction stops belonging to this session and waits under `name`
   * until it is finished by commitPrepared() or rollbackPrepared() - which
   * may run on another connection, in another process, after this one is
   * gone. That is the point: it lets several databases agree to commit
   * before any of them actually does.
   *
   * ```ts
   * await connection.startTransaction();
   * await connection.query(sql`insert into t values (${1})`);
   * await connection.prepareTransaction('tx1');
   * // ...later, anywhere:
   * await other.commitPrepared('tx1');
   * ```
   *
   * PostgreSQL ships with `max_prepared_transactions` at zero, so this
   * fails until the server is configured for it.
   *
   * @param name - The name to identify the prepared transaction by.
   */
  prepareTransaction(name: string): Promise<void> {
    return this._captureErrorStack(this._intlCon.prepareTransaction(name));
  }

  /**
   * Commits a transaction left waiting by prepareTransaction(), by name.
   * Runs outside any transaction and needs no connection to the session
   * that prepared it.
   *
   * @param name - Name of the previously prepared transaction.
   */
  commitPrepared(name: string): Promise<void> {
    return this._captureErrorStack(this._intlCon.commitPrepared(name));
  }

  /**
   * Discards a transaction left waiting by prepareTransaction(), by name.
   *
   * @param name - Name of the previously prepared transaction.
   */
  rollbackPrepared(name: string): Promise<void> {
    return this._captureErrorStack(this._intlCon.rollbackPrepared(name));
  }

  /**
   * Creates a savepoint, starting a transaction first when none is open.
   * That transaction is counted like a `startTransaction()` call, so it
   * still needs a `commit()` or `rollback()` of its own.
   *
   * If a savepoint under the same `name` is already open, this marks a
   * nested level of it instead: calls are counted per name, only the
   * outermost one sends `SAVEPOINT`, and each needs a matching
   * `releaseSavepoint()`.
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
   * Rolls back the current transaction to the given savepoint, discarding
   * everything done since it was created.
   *
   * Not counted the way `releaseSavepoint()` is: it clears the nesting
   * count of `name` at once. A `releaseSavepoint(name)` still pending
   * further up the call stack then sends `RELEASE SAVEPOINT` for a
   * savepoint the server no longer has, and the server rejects it.
   *
   * @param name - Name of the savepoint.
   * @throws Error When `name` is not a valid savepoint name.
   */
  rollbackToSavepoint(name: string): Promise<void> {
    return this._captureErrorStack(this._intlCon.rollbackToSavepoint(name));
  }

  /**
   * Releases (destroys) a savepoint, keeping the changes made since it was
   * created, or unwinds one nesting level of it.
   *
   * Calls are counted per name, like `savepoint()`: while more than one
   * `savepoint(name)` call is unmatched, this only lowers the count, and
   * `RELEASE SAVEPOINT` goes out with the last one.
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
   * Subscribes to a `NOTIFY` channel, sending `LISTEN` the first time
   * this connection hears of it.
   *
   * Several callbacks can share a channel; only the first costs a round
   * trip. The channel may be any name PostgreSQL accepts, up to 63 bytes
   * in UTF-8. A name that could be written unquoted is folded to lower case,
   * as the server folds an unquoted `LISTEN`/`NOTIFY` identifier, so a
   * mixed-case name matches the channel the server actually delivers on;
   * any other name is used exactly as given.
   *
   * ```ts
   * await connection.listen('order_placed', msg => {
   *   console.log(msg.payload);
   * });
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
   * Drops every callback on one channel and sends `UNLISTEN` for it.
   *
   * Does nothing when the channel was never listened to. The name is
   * folded to lower case the same way `listen()` folds it.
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

  /** Drops every callback on every channel, with one `UNLISTEN *`. */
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

  protected async _close(): Promise<void> {
    if (this._notificationListeners?.eventNames().length)
      await this.unListenAll();
    if (this.inTransaction) await this.rollback();
    if (this._pool) {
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
}
