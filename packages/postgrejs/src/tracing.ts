import diagnosticsChannel, {
  type TracingChannel,
} from 'node:diagnostics_channel';
import type { Connection } from './connection/connection.js';
import type { Cursor } from './connection/cursor.js';
import type { Pool } from './connection/pool.js';
import type { PreparedStatement } from './connection/prepared-statement.js';
import type { BatchResult } from './interfaces/batch-result.js';
import type { ConnectionConfiguration } from './interfaces/database-connection-params.js';
import type { QueryResult } from './interfaces/query-result.js';
import type { ScriptResult } from './interfaces/script-result.js';

/**
 * What `postgrejs:query` publishes for one `Connection.query()` call, and
 * `pool.query()` through the connection it lands on.
 *
 * A subscriber may replace `sql` in its `start` handler, and the driver
 * then sends the replaced text: this is how a trace comment is put in
 * front of the statement for database monitoring. Error positions the
 * server reports refer to the replaced text. A statement whose text
 * changes on every call is never prepared and reused, so a comment that
 * carries a per-call trace id costs a parse on every query.
 *
 * `result` is set once the query resolves, `error` once it rejects.
 */
export interface QueryTraceContext {
  /** The statement as it will be sent. */
  sql: string;
  /** How many bind parameters the statement carries. Their values are not published. */
  paramCount: number;
  /** The connection that runs the statement. */
  connection: Connection;
  /** The query's result, set once it resolves. */
  result?: QueryResult;
  /** The error the operation failed with, set once it fails. */
  error?: unknown;
}

/**
 * The transaction commands postgrejs sends for `startTransaction()`,
 * `commit()`, `rollback()`, the savepoint methods and two-phase commit.
 */
export type TransactionCommand =
  | 'BEGIN'
  | 'COMMIT'
  | 'ROLLBACK'
  | 'SAVEPOINT'
  | 'RELEASE SAVEPOINT'
  | 'ROLLBACK TO SAVEPOINT'
  | 'PREPARE TRANSACTION'
  | 'COMMIT PREPARED'
  | 'ROLLBACK PREPARED';

/**
 * What `postgrejs:execute` publishes for one `Connection.execute()` call
 * (the Simple Query protocol, one or more statements in a script), and
 * for each transaction command a transaction method sends. `sql` can be
 * replaced in `start` as described for {@link QueryTraceContext}.
 *
 * A transaction method publishes only when it sends something: a nested
 * `startTransaction()` or `commit()` that only moves the depth count
 * publishes nothing. The `BEGIN` an `autoCommit: false` statement opens
 * for itself, and the savepoint `rollbackOnError` puts around a
 * statement, are part of that statement and are not published.
 */
export interface ExecuteTraceContext {
  /** The script as it will be sent. */
  sql: string;
  /** The connection that runs the script. */
  connection: Connection;
  /** Set when a transaction method sent the script, to the command it is. */
  command?: TransactionCommand;
  /** The script's result, set once it resolves. */
  result?: ScriptResult;
  /** The error the operation failed with, set once it fails. */
  error?: unknown;
}

/**
 * What `postgrejs:pool:acquire` publishes while a caller waits for a
 * connection from a pool, including the time it takes to open a new one.
 * This is the wait that a query span alone would hide.
 */
export interface PoolAcquireTraceContext {
  /** The pool being waited on. */
  pool: Pool;
  /** The connection handed out. */
  result?: Connection;
  /** The error the operation failed with, set once it fails. */
  error?: unknown;
}

/**
 * What `postgrejs:connect` publishes while a new connection is opened:
 * the socket, TLS, authentication and the startup commands.
 */
export interface ConnectTraceContext {
  /**
   * The configuration being connected with. It includes the password, so
   * do not log it as it is.
   */
  config: ConnectionConfiguration;
  /** The pool opening the connection, when a pool is. */
  pool?: Pool;
  /** The server's backend process id, set once the connection is ready. */
  processID?: number;
  /**
   * The host connected to, set when the attempt ends: with several hosts
   * configured, the one reached, or the last one tried if none was.
   */
  host?: string;
  /** The port of `host`. */
  port?: number;
  /** The error the operation failed with, set once it fails. */
  error?: unknown;
}

/**
 * What `postgrejs:copy` publishes for one COPY, from `copyTo()`,
 * `copyFrom()` or `copyFromRows()`.
 *
 * The operation lasts from the moment the statement is sent until the
 * server reports it finished (ReadyForQuery), not until `copyTo()` or
 * `copyFrom()` resolves: those resolve as soon as the server accepts the
 * copy. A small export can be over by then, sent whole in one packet; a
 * larger one is held by backpressure, and a consumer that reads slowly
 * keeps the copy, and the operation, open for as long as it holds the
 * server.
 *
 * `sql` can be replaced in `start` as described for
 * {@link QueryTraceContext}. `rowCount` and `bytes` are set by the time
 * the operation ends, whether it succeeded or not.
 */
export interface CopyTraceContext {
  /** The COPY statement as it will be sent. */
  sql: string;
  /** `to` for COPY ... TO STDOUT, `from` for COPY ... FROM STDIN. */
  direction: 'to' | 'from';
  /** The connection that runs the copy. */
  connection: Connection;
  /** The destination table, when `copyFromRows()` was given one by name. */
  table?: string;
  /** Rows the server reported for the copy. */
  rowCount?: number;
  /** Bytes of CopyData sent or received. */
  bytes?: number;
  /**
   * True when a `copyTo()` stream was destroyed by its consumer before the
   * end. The server still finishes the copy and its output is discarded,
   * so this is not an error.
   */
  aborted?: boolean;
  /** The error the operation failed with, set once it fails. */
  error?: unknown;
}

/**
 * What `postgrejs:prepare` publishes for one `Connection.prepare()` or
 * `pool.prepare()` call: the Parse and Describe round trip that creates a
 * prepared statement on the server.
 *
 * `copyFromRows()` publishes here too when it has to look up the columns
 * of its table before the COPY: it describes a query on the table the same
 * way, as an unnamed statement that is never run. `table` is set then,
 * and `result` is not, since no prepared statement is left behind.
 *
 * `sql` can be replaced in `start` as described for
 * {@link QueryTraceContext}. The replaced text is what the statement is
 * prepared with, and every later execution of it runs that text, so a
 * comment put in front of it here is fixed for the statement's lifetime.
 */
export interface PrepareTraceContext {
  /** The statement as it will be prepared. */
  sql: string;
  /** How many parameter types the caller declared. The server may resolve more. */
  paramTypeCount: number;
  /** The connection the statement is prepared on. */
  connection: Connection;
  /** The table whose columns `copyFromRows()` is looking up. */
  table?: string;
  /** The prepared statement, once the server has accepted it. */
  result?: PreparedStatement;
  /** The error the operation failed with, set once it fails. */
  error?: unknown;
}

/**
 * What `postgrejs:statement:execute` publishes for one `execute()` or
 * `executeBatch()` call on a prepared statement.
 *
 * Unlike the other statement channels, `sql` here is only for reading:
 * the statement was prepared with its text, and an execution sends a
 * Bind and an Execute that refer to it by name, so there is no text to
 * replace.
 *
 * A statement that `Connection.query()` prepares and runs for itself, as
 * it does for a cursor, is published on `postgrejs:query` only.
 */
export interface StatementExecuteTraceContext {
  /** The text the statement was prepared with. */
  readonly sql: string;
  /** The prepared statement being run. */
  statement: PreparedStatement;
  /** The connection the statement runs on. */
  connection: Connection;
  /**
   * How many bind parameters each execution carries: the length of the
   * first parameter set of a batch. Their values are not published.
   */
  paramCount: number;
  /** How many parameter sets an `executeBatch()` runs. Not set for `execute()`. */
  batchSize?: number;
  /** A `QueryResult` from `execute()`, a `BatchResult` from `executeBatch()`. */
  result?: QueryResult | BatchResult;
  /** The error the operation failed with, set once it fails. */
  error?: unknown;
}

/**
 * What `postgrejs:pipeline` publishes for one `Connection.pipeline()` call:
 * every statement sent before any reply is read, closed by a single Sync.
 *
 * Each statement's `sql` can be replaced in `start` as described for
 * {@link QueryTraceContext}. When the server rejects one, `error.failedIndex`
 * says which.
 */
export interface PipelineTraceContext {
  /** The statements, in the order they are sent. */
  statements: {
    /** The statement as it will be sent. */
    sql: string;
    /** How many bind parameters it carries. Their values are not published. */
    paramCount: number;
  }[];
  /** The connection that runs the pipeline. */
  connection: Connection;
  /** One result per statement, by position. */
  result?: QueryResult[];
  /** The error the operation failed with, set once it fails. */
  error?: unknown;
}

/**
 * What `postgrejs:cursor:fetch` publishes for each batch a cursor reads:
 * one Execute of the portal behind it, for up to `fetchCount` rows, and
 * the decoding of the rows that come back.
 *
 * The statement that opened the cursor is published on `postgrejs:query`
 * or `postgrejs:statement:execute`, and is over by the time the first
 * batch is read: opening a cursor reads no rows. `sql` is only for
 * reading here, as no statement text is sent.
 */
export interface CursorFetchTraceContext {
  /** The statement the cursor reads the result of. */
  readonly sql: string;
  /** The connection the cursor reads from. */
  connection: Connection;
  /** The cursor reading the batch. */
  cursor: Cursor;
  /** How many rows were asked for. */
  fetchCount: number;
  /** How many rows came back. */
  rowCount?: number;
  /** True when no rows came back, so the cursor closed itself. */
  done?: boolean;
  /** The error the operation failed with, set once it fails. */
  error?: unknown;
}

/**
 * The `node:diagnostics_channel` tracing channels postgrejs publishes on.
 *
 * Each one is a `TracingChannel`, so a subscriber gets `start`, `end`,
 * `asyncStart`, `asyncEnd` and `error` events with the same context
 * object, and an `AsyncLocalStorage` bound to `start` is active for the
 * whole operation. Nothing is published, and nothing is allocated for it,
 * while a channel has no subscribers.
 *
 * Each key names one channel, which can also be reached by its name with
 * `diagnosticsChannel.tracingChannel(name)`:
 *
 * | key | channel name | context |
 * | --- | --- | --- |
 * | `query` | `postgrejs:query` | {@link QueryTraceContext} |
 * | `execute` | `postgrejs:execute` | {@link ExecuteTraceContext} |
 * | `poolAcquire` | `postgrejs:pool:acquire` | {@link PoolAcquireTraceContext} |
 * | `connect` | `postgrejs:connect` | {@link ConnectTraceContext} |
 * | `copy` | `postgrejs:copy` | {@link CopyTraceContext} |
 * | `prepare` | `postgrejs:prepare` | {@link PrepareTraceContext} |
 * | `statementExecute` | `postgrejs:statement:execute` | {@link StatementExecuteTraceContext} |
 * | `pipeline` | `postgrejs:pipeline` | {@link PipelineTraceContext} |
 * | `cursorFetch` | `postgrejs:cursor:fetch` | {@link CursorFetchTraceContext} |
 *
 * Every context also has `error?: unknown`, set once the operation fails.
 * Added in 3.15.0.
 *
 * ```ts
 * import diagnosticsChannel from 'node:diagnostics_channel';
 *
 * diagnosticsChannel.tracingChannel('postgrejs:query').subscribe({
 *   start(ctx) { ... },
 *   asyncEnd(ctx) { ... },
 *   error(ctx) { ... },
 * });
 * ```
 */
export const tracingChannels = {
  query: diagnosticsChannel.tracingChannel<QueryTraceContext, unknown>(
    'postgrejs:query',
  ),
  execute: diagnosticsChannel.tracingChannel<ExecuteTraceContext, unknown>(
    'postgrejs:execute',
  ),
  poolAcquire: diagnosticsChannel.tracingChannel<
    PoolAcquireTraceContext,
    unknown
  >('postgrejs:pool:acquire'),
  connect: diagnosticsChannel.tracingChannel<ConnectTraceContext, unknown>(
    'postgrejs:connect',
  ),
  copy: diagnosticsChannel.tracingChannel<CopyTraceContext, unknown>(
    'postgrejs:copy',
  ),
  prepare: diagnosticsChannel.tracingChannel<PrepareTraceContext, unknown>(
    'postgrejs:prepare',
  ),
  statementExecute: diagnosticsChannel.tracingChannel<
    StatementExecuteTraceContext,
    unknown
  >('postgrejs:statement:execute'),
  pipeline: diagnosticsChannel.tracingChannel<PipelineTraceContext, unknown>(
    'postgrejs:pipeline',
  ),
  cursorFetch: diagnosticsChannel.tracingChannel<
    CursorFetchTraceContext,
    unknown
  >('postgrejs:cursor:fetch'),
};

/**
 * What `postgrejs:pool:create`, `postgrejs:pool:close` and
 * `postgrejs:pool:timeout` publish.
 */
export interface PoolEventMessage {
  /** The pool the event happened on. */
  pool: Pool;
}

/** What `postgrejs:pool:checkout` and `postgrejs:pool:checkin` publish. */
export interface PoolCheckoutMessage {
  /** The pool the connection belongs to. */
  pool: Pool;
  /**
   * An opaque object standing for the pooled connection, the same one in
   * a checkout and the checkin that ends it. It is not a `Connection`.
   */
  resource: object;
}

/**
 * Plain `node:diagnostics_channel` channels on which pools report what
 * they do, for metrics on how full a pool is and how long its
 * connections are held:
 *
 * - `postgrejs:pool:create` (key `create`) when a pool is constructed,
 *   and `postgrejs:pool:close` (key `close`) once it has closed;
 * - `postgrejs:pool:checkout` (key `checkout`) when a pooled connection
 *   is handed out, by `acquire()` or to a pipelined `pool.query()`, and
 *   `postgrejs:pool:checkin` (key `checkin`) when it comes back;
 * - `postgrejs:pool:timeout` (key `timeout`) when a caller gave up
 *   waiting, after `acquireTimeoutMillis`.
 *
 * `create`, `close` and `timeout` publish a {@link PoolEventMessage};
 * `checkout` and `checkin` publish a {@link PoolCheckoutMessage}. Each
 * channel can also be reached by its name with
 * `diagnosticsChannel.channel(name)`, for example
 * `diagnosticsChannel.channel('postgrejs:pool:checkout')`.
 *
 * Nothing is published while a channel has no subscribers. Added in
 * 3.15.0.
 */
export const poolChannels = {
  create: diagnosticsChannel.channel('postgrejs:pool:create'),
  close: diagnosticsChannel.channel('postgrejs:pool:close'),
  checkout: diagnosticsChannel.channel('postgrejs:pool:checkout'),
  checkin: diagnosticsChannel.channel('postgrejs:pool:checkin'),
  timeout: diagnosticsChannel.channel('postgrejs:pool:timeout'),
};

/**
 * Whether anything listens on any of a tracing channel's five events.
 *
 * @internal
 */
/* Asked of each event channel rather than of the TracingChannel itself:
   Bun 1.4 implements tracePromise() but leaves TracingChannel.hasSubscribers
   undefined, which would read as "nobody listens" there forever. */
export function isTraced(channel: TracingChannel<any, any>): boolean {
  return (
    channel.start.hasSubscribers ||
    channel.end.hasSubscribers ||
    channel.asyncStart.hasSubscribers ||
    channel.asyncEnd.hasSubscribers ||
    channel.error.hasSubscribers
  );
}
