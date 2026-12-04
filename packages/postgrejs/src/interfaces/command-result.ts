import type { Row } from '../types.js';
import type { FieldInfo } from './field-info.js';

/**
 * What one statement answered with: its rows, what its columns were, and
 * what the server said it did.
 *
 * `QueryResult` is this plus a cursor; a script's results are a list of
 * these, one per statement in it.
 */
export interface CommandResult {
  /**
   * Name of the command (INSERT, SELECT, UPDATE, etc.)
   */
  command?: string;
  /**
   * Contains information about fields in column order
   */
  fields?: FieldInfo[];
  /**
   * Contains array of row data
   */
  rows?: Row[];
  /**
   * Contains row type - `'custom'` when a custom `RowDecoder` instance was
   * supplied via `rowDecoder` (there's no way to know what shape it returns)
   */
  rowType?: 'array' | 'object' | 'custom';
  /**
   * Time the command took, in milliseconds. Only measured when `timing` is
   * enabled (off by default; see `DatabaseConnectionParams.timing`).
   */
  executeTime?: number;
  /**
   * True when the statement stopped at the `fetchCount` limit, so `rows`
   * holds only the first rows. It is also set when the result had exactly
   * `fetchCount` rows. Use a `Cursor` to read a large result in batches.
   */
  /* Only ever set when an explicit fetchCount was given; the server does
     not look ahead. The suspended portal is discarded by the Sync that
     follows. */
  suspended?: boolean;
  /**
   * How many rows an INSERT, UPDATE, DELETE or MERGE changed. Undefined for
   * other commands, SELECT included; see `rowCount` for those.
   */
  /* MERGE reports its total of inserted, updated and deleted rows, and
     needs PostgreSQL 15+. */
  rowsAffected?: number;
  /**
   * The row count from the server's command tag, for INSERT, UPDATE,
   * DELETE, MERGE, SELECT, MOVE, FETCH and COPY: rows returned for SELECT
   * and FETCH, rows moved past for MOVE. The same figure `pg` reports.
   * Undefined when the tag has no count or the statement stopped at
   * `fetchCount`. Added in 3.17.0.
   *
   * @example
   * ```ts
   * const r = await connection.query('move 3 in cur');
   * r.rowCount;     // 3
   * r.rowsAffected; // undefined: a MOVE changes nothing
   * ```
   */
  /* A COPY runs through copyTo() or copyFrom(), whose streams have a
     rowCount of their own. */
  rowCount?: number;
}
