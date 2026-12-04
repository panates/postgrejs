import type { DataTypeMap } from '../data-type-map.js';
import type { RowDecoder } from '../util/row-decoder.js';
import type { DataMappingOptions } from './data-mapping-options.js';

/**
 * What `execute()` takes for a script of several statements - how much of
 * each result to keep, and how to read the rows it does.
 *
 * A script runs over the Simple Query protocol, so unlike `QueryOptions`
 * there are no `params`, no `cursor`, no `columnFormat` and no
 * `fetchCount`.
 */
export interface ScriptExecuteOptions extends DataMappingOptions {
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
