import { updateErrorMessage } from '@jsopen/objects';
import DoublyLinked from 'doublylinked';
import { TaskQueue } from 'power-tasks';
import type { CursorEvents } from '../interfaces/cursor-events.js';
import type { FieldInfo } from '../interfaces/field-info.js';
import type { QueryOptions } from '../interfaces/query-options.js';
import { SafeEventEmitter } from '../safe-event-emitter.js';
import {
  type CursorFetchTraceContext,
  isTraced,
  tracingChannels,
} from '../tracing.js';
import type { AnyParseFunction, Maybe, Row } from '../types.js';
import type { RowDecoder } from '../util/row-decoder.js';
import {
  dataRowBytes,
  resolveRowDecoder,
  resolveRowType,
} from '../util/row-decoder.js';
import type { Portal, PortalExecuteResult } from './portal.js';
import type { PreparedStatement } from './prepared-statement.js';

/**
 * Reads a query result a batch of rows at a time, instead of all at once.
 *
 * Use a cursor for a result too large to hold in memory. Pass
 * `cursor: true` to `query()` or `PreparedStatement.execute()`, and read
 * the rows from `result.cursor`. For results that fit in memory, a plain
 * `query()` is simpler.
 *
 * Things to know:
 *
 * - Rows are fetched `fetchCount` at a time (100 by default), only when
 *   they are asked for.
 * - The cursor closes itself when the rows run out. A `for await` loop
 *   closes it however the loop ends.
 * - Otherwise, such as when you leave a `next()` loop early, call
 *   `close()` or declare the cursor with `await using`.
 * - Do not run other statements on the same connection while the cursor
 *   is open, unless it was opened inside an explicit transaction. They
 *   end the cursor.
 * - It emits `fetch` with each batch and `close` once. See
 *   `CursorEvents`.
 *
 * @example
 * ```ts
 * const result = await connection.query('select * from big_table', {
 *   cursor: true,
 *   fetchCount: 500,
 * });
 * for await (const row of result.cursor!) {
 *   handle(row); // one row at a time, 500 per round trip
 * }
 * ```
 */
/* Backed by a server-side portal.

   The portal lives inside the implicit transaction the statement opened,
   so any other statement on the same connection ends it - see
   _fetchRows() for what that looks like when it happens, and why the
   error says more than the server's own does. */
export class Cursor
  extends SafeEventEmitter<CursorEvents>
  implements AsyncDisposable
{
  private readonly _statement: PreparedStatement;
  private readonly _portal: Portal;
  private readonly _parsers: AnyParseFunction[];
  private readonly _queryOptions: QueryOptions;
  private readonly _rowDecoder: RowDecoder;
  private _taskQueue = new TaskQueue({ concurrency: 1 });
  private _rows = new DoublyLinked();
  private _closed = false;
  /** What the columns of every row this cursor returns are. */
  readonly fields: FieldInfo[];

  /**
   * Not called by user code: `PreparedStatement.execute()` creates the
   * cursor when `cursor: true` is passed, and it reaches the caller as
   * `QueryResult.cursor`.
   *
   * @param statement - The statement whose portal this reads.
   * @param portal - The server-side portal holding the rows.
   * @param fields - The columns of each row.
   * @param parsers - One decoder per column.
   * @param queryOptions - The options of the query that opened it.
   */
  constructor(
    statement: PreparedStatement,
    portal: Portal,
    fields: FieldInfo[],
    parsers: AnyParseFunction[],
    queryOptions: QueryOptions,
  ) {
    super();
    this._statement = statement;
    this._portal = portal;
    this._parsers = parsers;
    this._queryOptions = queryOptions;
    this.fields = fields;
    this._rowDecoder = resolveRowDecoder(queryOptions);
  }

  /**
   * The shape of the rows this cursor returns: `'array'`, `'object'`, or
   * `'custom'` when a `RowDecoder` of the caller's own produces them.
   * Follows the `rowDecoder` and `objectRows` options of the query that
   * opened the cursor.
   */
  get rowType(): 'array' | 'object' | 'custom' {
    return resolveRowType(this._queryOptions);
  }

  /**
   * Whether the cursor is finished: the rows ran out, `close()` was
   * called, or the portal was lost.
   */
  get isClosed(): boolean {
    return this._closed;
  }

  /**
   * Returns the next row, or `undefined` once there are none left.
   *
   * Use it to read rows one by one by hand. A `for await` loop over the
   * cursor does the same and closes the cursor for you.
   *
   * Things to know:
   *
   * - It fetches the next batch from the server when the current one is
   *   used up.
   * - It closes the cursor when the rows run out.
   *
   * @example
   * ```ts
   * const { cursor } = await connection.query('select id from jobs', {
   *   cursor: true,
   * });
   * let row;
   * while ((row = await cursor!.next()) !== undefined) {
   *   if (!(await handle(row))) break;
   * }
   * await cursor!.close(); // needed after break
   * ```
   *
   * @returns The next row, or `undefined` at the end.
   */
  async next(): Promise<Maybe<Row>> {
    if (!this._rows.length) {
      if (this._closed) return;
      await this._fetchRows();
    }
    return this._rows.shift();
  }

  /**
   * Returns up to `nRows` rows, fetching as many batches as it takes.
   *
   * Use it to process rows in chunks of your own size, such as for bulk
   * inserts elsewhere.
   *
   * Things to know:
   *
   * - It returns fewer rows than asked only at the end of the result.
   * - It returns an empty array once the cursor is closed. That is how to
   *   tell the end of the result.
   *
   * @example
   * ```ts
   * const { cursor } = await connection.query('select * from events', {
   *   cursor: true,
   * });
   * let rows = await cursor!.fetch(1000);
   * while (rows.length) {
   *   await archive(rows);
   *   rows = await cursor!.fetch(1000);
   * }
   * ```
   *
   * @param nRows - How many rows to read at most.
   * @returns The rows read, in order.
   */
  async fetch(nRows: number): Promise<Row[]> {
    const out: Row[] = [];
    if (this._closed) return out;
    let i: number;
    for (i = 0; i < nRows; i++) {
      if (!this._rows.length) await this._fetchRows();
      if (this._rows.length) out.push(this._rows.shift());
      else break;
    }
    return out;
  }

  /**
   * Closes the cursor and frees what it holds on the server.
   *
   * Called for you when the rows run out or a `for await` loop ends.
   * Calling it again does nothing. Emits `close`. When the connection was
   * lost there is nothing left to free, and it closes without an error.
   */
  async close(): Promise<void> {
    if (this._closed) return;
    const combined = await this._statement._maybeCloseWithPortal(
      this._portal.name!,
    );
    if (!combined) await this._portal.close();
    this.emit('close');
    this._closed = true;
  }

  /** Reads one batch from the portal and queues it up for the callers. */
  /* Both callers (next()/fetch()) already gate on _closed with no await
     in between, so the test below cannot currently observe a change -
     kept as a backstop for this method's own contract rather than for
     anything that reaches it today. */
  private async _fetchRows(): Promise<void> {
    if (this._closed) return;
    if (isTraced(tracingChannels.cursorFetch)) {
      const statement = this._statement;
      const context: CursorFetchTraceContext = {
        sql: statement.sql,
        connection: statement.connection,
        cursor: this,
        fetchCount: this._queryOptions.fetchCount ?? 100,
      };
      return tracingChannels.cursorFetch.tracePromise(
        () => this._fetchBatch(context),
        context,
      );
    }
    return this._fetchBatch();
  }

  /**
   * One Execute of the portal, its rows decoded and queued.
   *
   * @param context - Told how many rows came back, when traced.
   */
  /* Traced from outside the task queue, in the caller's context, so the
     span has the caller's parent and covers what the caller waited. */
  private async _fetchBatch(context?: CursorFetchTraceContext): Promise<void> {
    const portal = this._portal;
    await this._taskQueue
      .enqueue(async () => {
        const queryOptions = this._queryOptions;
        let r: Maybe<PortalExecuteResult>;
        try {
          r = await portal.execute(queryOptions.fetchCount ?? 100);
        } catch (e: any) {
          // 34000 here means the portal is gone, and the only thing that
          // takes a portal away mid-cursor is another statement on this
          // connection: its Sync ends the implicit transaction the portal
          // lives in. The server's own message says nothing about why, and
          // a caller cannot act on it without knowing. Closing first keeps
          // the statement from leaking and lets whoever is holding the
          // connection for this cursor (Pool.query()) have it back.
          if (e?.code === '34000') {
            await this.close().catch(() => undefined);
            updateErrorMessage(
              e,
              e.message +
                ' - the portal was destroyed by another statement running on' +
                ' the same connection, which ends the implicit transaction it' +
                ' lives in. Open the cursor inside an explicit transaction, or' +
                ' give it a connection of its own.',
            );
          }
          throw e;
        }
        if (r && r.rows && r.rows.length) {
          const rows: any[] = r.rows;
          if (this._parsers) {
            const fields = this.fields;
            const parsers = this._parsers;
            const rowDecoder = this._rowDecoder;
            const rowLen = rows.length;
            let i: number;
            for (i = 0; i < rowLen; i++) {
              const raw = rows[i];
              rows[i] = rowDecoder.decodeAt
                ? rowDecoder.decodeAt(
                    parsers,
                    raw.buffer,
                    raw.offset,
                    raw.len,
                    raw.columnCount,
                    this._queryOptions,
                    fields,
                  )
                : rowDecoder.decode(
                    parsers,
                    dataRowBytes(raw),
                    raw.columnCount,
                    this._queryOptions,
                    fields,
                  );
            }
          }
          this._rows.push(...rows);
          if (context) context.rowCount = rows.length;
          this.emit('fetch', rows);
        } else {
          if (context) {
            context.rowCount = 0;
            context.done = true;
          }
          await this.close();
        }
      })
      .toPromise();
  }

  /**
   * Iterates the remaining rows, a batch at a time, and closes the cursor
   * when the loop ends: when the rows run out, on `break`, or when the
   * loop body throws.
   *
   * @returns An iterator over the rows left to read.
   */
  /* Nothing is decoded ahead of what is asked for, so this streams a
     result larger than memory the same way next() does one row at a
     time. */
  async *[Symbol.asyncIterator](): AsyncIterableIterator<Row> {
    try {
      let row: Maybe<Row>;
      while ((row = await this.next()) !== undefined) yield row;
    } finally {
      await this.close();
    }
  }

  /** Closes the cursor, so `await using` can own one. */
  [Symbol.asyncDispose](): Promise<void> {
    return this.close();
  }
}
