import type { BindParam } from '../connection/bind-param.js';
import type { DataFormat } from '../constants.js';
import type { DataTypeMap } from '../data-type-map.js';
import type { RowDecoder } from '../util/row-decoder.js';
import type { DataMappingOptions } from './data-mapping-options.js';

/**
 * What `query()` and `execute()` take: the parameters, the shape of the
 * rows, how much of the result to read, and how to stop.
 *
 * Everything a `DataMappingOptions` carries applies here too, and a value
 * left out falls back to the connection's own setting.
 */
export interface QueryOptions extends DataMappingOptions {
  /**
   * Whether this statement commits on its own. `false` opens a transaction
   * if none is open, and it stays open until `commit()` or `rollback()`.
   * `true` inside an open transaction commits it after the statement.
   *
   * @defaultValue the connection's own `autoCommit`
   */
  /* A statement that is itself a transaction command (BEGIN, COMMIT,
     ROLLBACK...) runs as it is, whatever this says. */
  autoCommit?: boolean;
  /**
   * Whether this statement may be sent while other statements are still
   * running on the same connection. `false` waits until the connection is
   * idle and keeps it to itself until done.
   *
   * On a `Pool`, `true` also lets the statement share a connection other
   * callers are using, so session state (`SET`, temporary tables) is no
   * longer only yours. Statements with a `signal`, `autoCommit: false` or a cursor never
   * share a pooled connection.
   *
   * @defaultValue `true` on a `Connection`; on a `Pool`, the pool's own
   * `pipeline` setting, which is `false` unless set
   */
  /* PostgreSQL correlates responses to requests by order, so several
     statements can be on the wire at once, each under its own Sync and so
     with its own error boundary. On a Connection concurrent query() calls
     have always overlapped this way. `false` is not how a statement says it
     depends on an earlier one: pipelined statements on one connection run
     in submission order. It is for a statement that needs the connection
     for longer than the wire - session state, or a result the caller reads
     before deciding what to send next. SQL that opens a transaction or a
     COPY never shares a pooled connection either. Statements on different
     pooled connections have no order between them. */
  pipeline?: boolean;
  /**
   * Return rows as objects keyed by column name instead of arrays.
   *
   * @deprecated Use `rowDecoder: 'object'`, which does the same.
   * @defaultValue false
   */
  objectRows?: boolean;
  /**
   * Overrides the connection's `prepare` for this call: `false` keeps a
   * one-off statement out of the cache, `true` caches it anyway.
   *
   * @defaultValue the connection's own `prepare`
   */
  prepare?: boolean;
  /**
   * The shape of each row: `'array'`, `'object'`, or your own `RowDecoder`
   * subclass. Takes precedence over `objectRows`.
   *
   * @defaultValue 'array'
   */
  rowDecoder?: 'array' | 'object' | RowDecoder;
  /**
   * The type map that encodes parameters and decodes columns.
   *
   * @defaultValue GlobalTypeMap
   */
  typeMap?: DataTypeMap;
  /**
   * Return a `Cursor` instead of the rows. Open it inside a transaction or
   * on a connection of its own: another statement on the same connection
   * closes it. `Pool.query()` gives it its own connection.
   */
  /* The cursor reads through a portal, which lives only as long as the
     transaction that created it; outside an explicit one that is the
     implicit transaction, which the next statement ends. Pool.query()
     keeps the connection out of the pool until the cursor closes. */
  cursor?: boolean;
  /** The values of the statement's `$1`, `$2`... parameters. */
  params?: (BindParam | any)[];
  /**
   * Transfer format of each column, or one format for all of them.
   *
   * @defaultValue DataFormat.binary
   */
  columnFormat?: DataFormat | DataFormat[];
  /**
   * The most rows to fetch; 0 means all. If the limit cuts the result,
   * `suspended` is set and the rest cannot be fetched later: use a `Cursor`
   * to read a large result in pieces. For a cursor this is the batch size.
   *
   * @defaultValue 0 for query(), 100 for a Cursor's batches
   */
  /* The portal is discarded by the Sync that closes the call, which is why
     the remainder is lost. */
  fetchCount?: number;
  /**
   * Whether a statement that fails inside a transaction leaves the
   * transaction usable - see `DatabaseConnectionParams.rollbackOnError`.
   *
   * @defaultValue the connection's own `rollbackOnError`, which is `true`
   * unless set
   */
  rollbackOnError?: boolean;

  /**
   * Cancels the statement on the server when the signal fires; the call
   * then rejects with the signal's reason. Use `AbortSignal.timeout(ms)`
   * for a per-call timeout.
   */
  /* The database error is attached as `cause`. Cancelling is a request
     rather than a guarantee: it travels on its own connection and the
     statement may finish first, so the call settles when the server has
     finished with it, not the moment abort() is called. */
  signal?: AbortSignal;
  /**
   * Overrides the connection's own `asyncErrorHandling` for this call only -
   * see `DatabaseConnectionParams.asyncErrorHandling`.
   * @defaultValue the connection's own setting
   */
  asyncErrorHandling?: boolean;
  /**
   * Overrides the connection's own `timing` for this call only - see
   * `DatabaseConnectionParams.timing`.
   * @defaultValue the connection's own setting
   */
  timing?: boolean;
}
