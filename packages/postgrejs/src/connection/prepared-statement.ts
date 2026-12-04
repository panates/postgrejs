import { DataTypeNames, DataTypeOIDs } from '../constants.js';
import { GlobalTypeMap } from '../data-type-map.js';
import type { BatchResult } from '../interfaces/batch-result.js';
import type { FieldInfo } from '../interfaces/field-info.js';
import type { QueryOptions } from '../interfaces/query-options.js';
import type { QueryResult } from '../interfaces/query-result.js';
import type { StatementPrepareOptions } from '../interfaces/statement-prepare-options.js';
import { Protocol } from '../protocol/protocol.js';
import { SafeEventEmitter } from '../safe-event-emitter.js';
import {
  isTraced,
  type StatementExecuteTraceContext,
  tracingChannels,
} from '../tracing.js';
import type { AnyParseFunction, Maybe, OID } from '../types.js';
import { withAbortSignal } from '../util/abort-signal.js';
import { getParsers } from '../util/get-parsers.js';
import { resolveColumnFormats } from '../util/resolve-column-formats.js';
import { resolveRowType } from '../util/row-decoder.js';
import {
  isTransactionCommand,
  refusesSavepoint,
} from '../util/transaction-command.js';
import { wrapRowDescription } from '../util/wrap-row-description.js';
import { BindParam } from './bind-param.js';
import type { Connection } from './connection.js';
import { Cursor } from './cursor.js';
import { getIntlConnection } from './intl-connection.js';
import { Portal } from './portal.js';

let statementCounter = 0;
let portalCounter = 0;

/**
 * A statement parsed once by the server and executed as many times as
 * the caller likes.
 *
 * Obtained from `Connection.prepare()` or `Pool.prepare()`. Each
 * `execute()` then costs a Bind and an Execute instead of a full Parse,
 * and the server plans it once - which is what makes it worth naming a
 * statement that runs in a loop. `executeBatch()` goes further and sends
 * every parameter set before waiting for any of them.
 *
 * ```ts
 * const statement = await connection.prepare(
 *   'update customers set city = $1 where id = $2',
 * );
 * await statement.execute({ params: ['Berlin', 1] });
 * await statement.execute({ params: ['Paris', 2] });
 * await statement.close();
 * ```
 *
 * A statement holds a server-side name until `close()`, and one taken
 * from a `Pool` holds that pool's connection with it, so it must be
 * closed - `await using` does it at the end of the scope.
 *
 * Events:
 *
 * - `close` `()` - the statement has been closed on the server, after
 *   every outstanding reference (see `close()`) was released.
 *
 * - `notice` `(msg)` - the server sent a `NoticeResponse`, as a
 *   `DatabaseError`, while this statement's own Close/Sync messages were
 *   in flight. The connection emits it too. Notices raised by
 *   `execute()` arrive on the connection only.
 */
export class PreparedStatement
  extends SafeEventEmitter
  implements AsyncDisposable
{
  private readonly _connection: Connection;
  private readonly _sql: string = '';
  private readonly _name: string = '';
  private readonly _paramTypes?: Maybe<OID>[];
  private _resolvedParamTypes?: OID[];
  private _fields?: Protocol.RowDescription[];
  protected _onErrorSavePoint: string;
  private _refCount = 0;
  private _closed = false;

  /**
   * Builds the handle; `prepare()` is what sends anything.
   *
   * @param connection - The connection this statement lives on.
   * @param sql - The statement text.
   * @param paramTypes - Declared parameter types, if the caller named any.
   */
  constructor(connection: Connection, sql: string, paramTypes?: OID[]) {
    super();
    this._connection = connection;
    this._name = 'S_' + ++statementCounter;
    this._sql = sql;
    this._paramTypes = paramTypes;
    this._onErrorSavePoint = 'SP_' + Math.round(Math.random() * 100000000);
  }

  /**
   * Parses the statement on the server and describes it, in one round
   * trip, so the first `execute()` already knows what its columns are.
   *
   * `Connection.prepare()` is the way to call this.
   *
   * @param connection - The connection to prepare on.
   * @param sql - The statement text.
   * @param options - Declared parameter types.
   * @returns The prepared statement.
   * @throws DatabaseError When the server refuses to parse it.
   */
  static async prepare(
    connection: Connection,
    sql: string,
    options?: StatementPrepareOptions,
  ): Promise<PreparedStatement> {
    const intoCon = getIntlConnection(connection);
    intoCon.assertConnected();
    const statement = new PreparedStatement(
      connection,
      sql,
      options?.paramTypes,
    );
    const { fields, resolvedParamTypes } = await intoCon.prepareOnce(
      sql,
      statement.paramTypes,
      statement.name!,
    );
    statement._fields = fields;
    statement._resolvedParamTypes = resolvedParamTypes;
    statement._refCount = 1;
    return statement;
  }

  /** The connection this statement was prepared on. */
  get connection(): Connection {
    return this._connection;
  }

  /** The name the server knows this statement by. */
  get name(): Maybe<string> {
    return this._name;
  }

  /** The statement text, as it was prepared. */
  get sql(): string {
    return this._sql;
  }

  /**
   * The parameter types the caller declared at `prepare()`, if any -
   * `resolvedParamTypes` is what the server made of them.
   */
  get paramTypes(): Maybe<Maybe<OID>[]> {
    return this._paramTypes;
  }

  /**
   * What the server made of each parameter, in order, as its Describe
   * answered - not what was asked for in `paramTypes`. `undefined` on a
   * statement that has not been prepared yet.
   *
   * A parameter the caller declared nothing for is resolved by the
   * server from where it appears: the column it is inserted into, the
   * operator it sits beside, the function it is passed to. It never
   * looks at the value, which is still three messages away, so this is
   * a property of the statement and does not change between executions.
   *
   * Useful for two things. It says what a parameter with no context
   * became - `select $1` resolves to `text`, which is why an array
   * there comes back as an array literal rather than an array. And it
   * is the type to name with `new BindParam(oid, v)` for a caller who
   * wants the binary encoding a large numeric array gives up by going
   * out untyped (see `isUnspecifiedParam`).
   */
  get resolvedParamTypes(): Maybe<OID[]> {
    return this._resolvedParamTypes;
  }

  /**
   * Runs the statement once, with one set of parameters.
   *
   * Takes the same options `Connection.query()` does, minus the SQL -
   * parameters, row shape, type mapping, `cursor`, a signal.
   *
   * A `BindParam` in `params` is unwrapped to its value. It cannot change
   * the parameter's type, which the statement fixed when it was prepared:
   * naming the type the parameter already has (declared in `paramTypes`,
   * or else `resolvedParamTypes`) is accepted, naming any other is an
   * error. The same rule holds for every set of `executeBatch()`.
   *
   * With `cursor: true` the result carries a `Cursor`, and the statement
   * stays open on the server until that cursor is closed too (see
   * `close()`).
   *
   * @param options - Parameters and how to read the result.
   * @returns The rows, the command tag, and what the columns were.
   * @throws DatabaseError When the server refuses the execution.
   * @throws `TypeError` When a `BindParam` names a type other than the
   * one this statement has for that parameter.
   */
  /* Not async itself, so that the untraced path hands back the promise
     unchanged. */
  execute(options: QueryOptions = {}): Promise<QueryResult> {
    if (isTraced(tracingChannels.statementExecute)) {
      const context: StatementExecuteTraceContext = {
        sql: this._sql,
        statement: this,
        connection: this._connection,
        paramCount: options.params?.length ?? 0,
      };
      return tracingChannels.statementExecute.tracePromise(
        () => this._executeUntraced(options),
        context,
      );
    }
    return this._executeUntraced(options);
  }

  /* execute() without the tracing: also what Connection.query() runs, through
     runStatement(), for a statement it prepared for itself.

     The options are merged with the connection's defaults here rather
     than deeper down, because a cursor keeps them and decodes its own
     rows with them long after this call is over. */
  protected async _executeUntraced(
    options: QueryOptions = {},
  ): Promise<QueryResult> {
    const intlCon = getIntlConnection(this.connection);
    options = intlCon.withDefaults(options);
    if (options.signal)
      return withAbortSignal(
        options.signal,
        () => intlCon.cancel(),
        () => this._executeWithTransaction(options),
      );
    return this._executeWithTransaction(options);
  }

  /**
   * Runs this statement once per parameter set, sending every Bind/Execute
   * before waiting for any of them and closing the lot with a single Sync.
   *
   * ```ts
   * const st = await connection.prepare('update users set name = $1 where id = $2');
   * const batch = await st.executeBatch([
   *   ['John', 1],
   *   ['Jane', 2],
   *   ['Bob', 3],
   * ]);
   * batch.results.map(r => r.rowsAffected); // [1, 1, 0]
   * batch.totalRowsAffected;                // 2
   * ```
   *
   * Three things follow from the single Sync, and they are the reasons to
   * reach for this over a loop or a Promise.all() of execute() calls:
   *
   * - **Speed.** Per-set Sync makes the server close an implicit
   *   transaction and answer ReadyForQuery every time. Collapsing that to
   *   one turned 1000 updates from 194ms (pipelined execute() calls) into
   *   21ms locally, with socket reads dropping from 972 to 3.
   * - **One transaction.** Unless an explicit transaction is already open,
   *   the whole batch commits or rolls back together. This differs from N
   *   separate execute() calls, where each commits on its own.
   * - **A failing set stops the rest.** PostgreSQL discards everything
   *   between an error and the Sync, so sets after a rejected one never
   *   run. The error carries `failedIndex` (which set was rejected) and
   *   `batchResults` (the ones that had completed) so the caller can see
   *   how far it got.
   *
   * Every set runs the same statement, so results map to sets by position.
   * Sets that return rows get them decoded into `rows` exactly as
   * `execute()` would, `rowDecoder` included; `fetchCount` does not apply,
   * since a portal suspended mid-batch would break that mapping - each set
   * runs to completion and buffers its rows.
   *
   * For a bulk INSERT specifically, `connection.copyFrom()` is faster
   * still, and a single `UPDATE ... FROM (VALUES ...)` beats this for bulk
   * updates of one shape - at the cost of PostgreSQL's 65535-parameter
   * ceiling. This is the general answer when neither fits.
   *
   * @param paramSets - One array of bind parameters per execution.
   * @param options - Applied to every set - the same options `execute()`
   *   takes, minus `fetchCount` and `cursor`, which a batch cannot honour.
   * @returns One result per set, in order, and the sum of their affected
   * rows.
   * @throws DatabaseError When the server rejects a set; `failedIndex`
   * and `batchResults` on it say which set and what completed before it.
   * @throws `TypeError` When `paramSets` is not an array, or a `BindParam`
   * names a type other than the one this statement has for that
   * parameter.
   * @throws Error When `options.cursor` is set: a batch runs every set to
   * completion under one Sync, so no portal is left to fetch from.
   */
  /* Not async itself, for the reason given on execute(). The checks run
     inside the traced call, so a rejected argument shows up on the span. */
  executeBatch(
    paramSets: any[][],
    options: QueryOptions = {},
  ): Promise<BatchResult> {
    if (isTraced(tracingChannels.statementExecute)) {
      const context: StatementExecuteTraceContext = {
        sql: this._sql,
        statement: this,
        connection: this._connection,
        paramCount: Array.isArray(paramSets) ? (paramSets[0]?.length ?? 0) : 0,
        batchSize: Array.isArray(paramSets) ? paramSets.length : 0,
      };
      return tracingChannels.statementExecute.tracePromise(
        () => this._executeBatchUntraced(paramSets, options),
        context,
      );
    }
    return this._executeBatchUntraced(paramSets, options);
  }

  /* executeBatch() without the tracing. */
  protected async _executeBatchUntraced(
    paramSets: any[][],
    options: QueryOptions = {},
  ): Promise<BatchResult> {
    if (!Array.isArray(paramSets))
      throw new TypeError('executeBatch() requires an array of parameter sets');
    if (options.cursor)
      throw new Error(
        'executeBatch() cannot return a cursor - a batch runs every set to ' +
          'completion under one Sync, so there is no portal left to fetch from',
      );
    const intlCon = getIntlConnection(this.connection);
    options = intlCon.withDefaults(options);
    if (!paramSets.length) return { results: [], totalRowsAffected: 0 };
    if (options.signal)
      return withAbortSignal(
        options.signal,
        () => intlCon.cancel(),
        () => this._executeBatchWithTransaction(paramSets, options),
      );
    return this._executeBatchWithTransaction(paramSets, options);
  }

  /**
   * Takes the value out of a `BindParam`, and refuses one that names a
   * type this statement is not.
   */
  /*
     A prepared statement's parameter types are fixed by its Parse, so a
     BindParam here cannot change one: the Bind's format code says
     binary or text, and the server decodes with the type it already
     resolved. Naming a different one and being believed would read the
     bytes as something else - which is why the mismatch is an error
     rather than something to quietly honour.

     It used to be neither: nothing unwrapped the object, so it reached
     the encoder as a value with no type of its own and went out as
     '' + v. A text column took "[object Object]" and said nothing.

     What it is compared against is what the caller declared at
     prepare(), or failing that what the server resolved - which is the
     same type either way, and is why an agreeing BindParam is simply
     unwrapped. Where there is nothing to compare against, the value is
     taken as given. */
  protected _unwrapBindParams(params: Maybe<any[]>): Maybe<any[]> {
    if (!params) return params;
    let out: any[] | undefined;
    const l = params.length;
    let i: number;
    let prm: any;
    let expected: Maybe<OID>;
    for (i = 0; i < l; i++) {
      prm = params[i];
      if (!(prm instanceof BindParam)) continue;
      expected = this._paramTypes?.[i] ?? this._resolvedParamTypes?.[i];
      if (expected != null && prm.oid !== expected)
        throw new TypeError(
          `Parameter $${i + 1} was given as ${typeLabel(prm.oid)}, but this ` +
            `prepared statement's $${i + 1} is ${typeLabel(expected)}. A ` +
            'prepared statement takes its parameter types at ' +
            'prepare(sql, { paramTypes }), and they cannot be changed per ' +
            'execution.',
        );
      out = out || params.slice();
      out[i] = prm.value;
    }
    return out || params;
  }

  /** Emits a notice on this statement and on its connection. */
  /* These are the three loops the statement keeps for its own close and
     cancel traffic; an execute() runs through the connection's loop
     instead and is forwarded there. Without this second hop a notice
     arriving on one of these three would be the only kind a caller
     holding a Connection never saw. Hard to provoke - DEALLOCATE does
     not normally raise one - which is why there is no test for it. */
  protected _emitNotice(msg: any): void {
    this.emit('notice', msg);
    getIntlConnection(this.connection).emit('notice', msg);
  }

  protected _executeBatchWithTransaction(
    paramSets: any[][],
    options: QueryOptions,
  ): Promise<BatchResult> {
    const intlCon = getIntlConnection(this.connection);
    return this._withTransaction(options, () =>
      intlCon.executeBatchReused(
        this.name!,
        this._fields,
        this.paramTypes,
        paramSets.map(set => this._unwrapBindParams(set) as any[]),
        options,
      ),
    );
  }

  protected async _executeWithTransaction(
    options: QueryOptions = {},
  ): Promise<QueryResult> {
    // The Bind+Execute+Sync path can carry the rollbackOnError savepoint
    // in its own round trip; the cursor path cannot, because the portal it
    // opens outlives this call and the savepoint has to outlive it too.
    return this._withTransaction(
      options,
      savepoint => this._execute(options, savepoint),
      !(options.cursor && this._fields),
    );
  }

  /**
   * Runs `fn` inside whatever transaction handling the connection's config
   * and `options` call for: an implicit BEGIN when autoCommit is off, a
   * SAVEPOINT to roll back to when one is already open, a COMMIT when the
   * call is the one turning autoCommit back on.
   *
   * Generic over `fn` rather than calling _execute() directly so that
   * executeBatch() gets the same handling for the batch as a whole. Per
   * set would be wrong twice over: the savepoints alone would add two
   * statements per set, and the batch already shares one transaction by
   * virtue of its single Sync, so a per-set savepoint could not roll one
   * set back independently anyway.
   */
  protected async _withTransaction<T>(
    options: QueryOptions = {},
    fn: (inlineSavepoint?: string) => Promise<T>,
    canInlineSavepoint = false,
  ): Promise<T> {
    const intlCon = getIntlConnection(this.connection);
    // See Connection._query(): a money parameter is written as an int64
    // of minor units, so the server's scale has to be known before the
    // Bind goes out.
    if (
      this.paramTypes?.includes(DataTypeOIDs.money) ||
      this.paramTypes?.includes(DataTypeOIDs._money) ||
      // And before any of this statement's own money columns are read:
      // a cursor and a batch both decode inside the message loop, where
      // there is no longer anywhere to ask from.
      intlCon.needsMoneyFormat(this._fields, options)
    )
      await intlCon.ensureMoneyFormat();

    const transactionCommand = isTransactionCommand(this.sql);
    let beginFirst = false;
    let commitLast = false;
    const autoCommit = options?.autoCommit;
    if (!transactionCommand) {
      if (
        (autoCommit != null ? autoCommit : intlCon.config.autoCommit) ===
          false &&
        !intlCon.inTransaction
      ) {
        beginFirst = true;
      }
      if (autoCommit && intlCon.inTransaction) commitLast = true;
    }
    if (beginFirst) await intlCon.execute('BEGIN');

    // See IntlConnection.execute()'s own rollbackOnError for why
    // intlCon.inTransaction goes first here but last in the checks below.
    const rollbackOnError =
      // See IntlConnection.execute(): `SET TRANSACTION` keeps the
      // implicit BEGIN and loses only the savepoint, which PostgreSQL
      // refuses to let it run inside.
      !refusesSavepoint(this.sql) &&
      intlCon.inTransaction &&
      (options?.rollbackOnError ?? intlCon.config.rollbackOnError ?? true);

    // When `fn` can put the savepoint on the wire itself, SAVEPOINT and
    // RELEASE ride along inside its single Sync instead of costing a round
    // trip each - measured at 51us for the pair that way against 511us as
    // two separate round trips. The error path is unchanged either way:
    // PostgreSQL discards everything between a failed statement and the
    // Sync, so an inlined RELEASE never runs, and ROLLBACK TO goes out on
    // its own below exactly as before.
    const inlineSavepoint =
      canInlineSavepoint && rollbackOnError && intlCon.inTransaction;
    if (rollbackOnError && intlCon.inTransaction && !inlineSavepoint)
      await intlCon.execute('SAVEPOINT ' + this._onErrorSavePoint);
    try {
      const result = await fn(
        inlineSavepoint ? this._onErrorSavePoint : undefined,
      );
      if (commitLast) await intlCon.execute('COMMIT');
      else if (rollbackOnError && intlCon.inTransaction && !inlineSavepoint) {
        await intlCon.execute('RELEASE ' + this._onErrorSavePoint + ';');
      }
      return result;
    } catch (e: any) {
      if (rollbackOnError && intlCon.inTransaction) {
        await intlCon.execute('ROLLBACK TO ' + this._onErrorSavePoint + ';');
      }
      throw e;
    }
  }

  /**
   * Closes the statement on the server and releases what it was holding
   * - the connection too, when it came from a pool.
   *
   * Each `Cursor` obtained from `execute({ cursor: true })` holds a
   * reference to the statement alongside the caller's own, so the
   * server-side statement (and a pooled connection) is released only
   * once every such cursor has been closed as well. `close` is emitted
   * then. Calling this after the statement has closed does nothing.
   */
  async close(): Promise<void> {
    if (this._closed) return;
    --this._refCount;
    if (this._refCount > 0) return;
    this._closed = true;
    await this._close();
  }

  /**
   * Asks the server to cancel whatever this statement's connection is
   * currently running. See Connection.cancel(); prefer the per-call `signal`
   * option, which reports the abort to the caller that asked for it.
   */
  async cancel(): Promise<void> {
    return getIntlConnection(this.connection).cancel();
  }

  protected async _execute(
    options: QueryOptions = {},
    savepoint?: string,
  ): Promise<QueryResult> {
    const intlCon = getIntlConnection(this.connection);
    const params = this._unwrapBindParams(options.params);
    if (options.cursor && this._fields) {
      intlCon.ref();
      let portal: Maybe<Portal> = new Portal(this, 'P_' + ++portalCounter);
      try {
        // prepare() already fetched this statement's RowDescription, so
        // fetchAsString's OID list can become per-column result format
        // codes on the Bind below with no round trip of its own.
        const typeMap = options.typeMap || GlobalTypeMap;
        const columnFormat = resolveColumnFormats(
          this._fields,
          options,
          typeMap,
        );
        const fields = await portal.bindAndRetrieveFields(
          params,
          options,
          columnFormat,
        );
        const parsers: AnyParseFunction[] = getParsers(
          typeMap,
          fields,
          options,
        );
        const resultFields: FieldInfo[] = wrapRowDescription(
          typeMap,
          fields,
          columnFormat,
          options,
        );
        const result: QueryResult = {
          command: undefined,
          fields: resultFields,
          rowType: resolveRowType(options),
          cursor: new Cursor(this, portal, resultFields, parsers, options),
        };
        this._refCount++;
        portal = undefined;
        return result;
      } finally {
        intlCon.unref();
        if (portal) await portal.close().catch(() => undefined);
      }
    }

    // Non-cursor path: Bind+Execute+Sync as a single round trip against an
    // unnamed portal, reusing the RowDescription prepare() already fetched
    // instead of re-Describing (and re-Close-ing) a fresh named portal on
    // every call.
    return intlCon.executeReused(
      this.name!,
      this._fields,
      this.paramTypes,
      params,
      options,
      savepoint,
    );
  }

  /**
   * Called by Cursor.close() instead of separately awaiting
   * Portal.close() then this.close(). Returns false (no wire action taken,
   * caller must still close just the portal itself) when either this
   * statement was already fully closed by someone else (mirrors close()'s
   * own `if (this._closed) return;` idempotency guard - re-sending
   * Close(statement) for an already-closed name would error) or the
   * decremented refcount is still above 0 (statement still referenced
   * elsewhere - e.g. another cursor from the same PreparedStatement, or
   * the statement's own +1 from prepare()). Returns true only when it
   * actually performed the combined Close(portal)+Close(statement)+Sync.
   */
  async _maybeCloseWithPortal(portalName: string): Promise<boolean> {
    if (this._closed) return false;
    --this._refCount;
    if (this._refCount > 0) return false;
    this._closed = true;
    const intoCon = getIntlConnection(this.connection);
    intoCon.ref();
    try {
      const socket = intoCon.socket;
      let error: Error | undefined;
      await socket.sendClosePortalAndStatementMessages(
        {
          portal: { type: 'P', name: portalName },
          statement: { type: 'S', name: this.name },
        },
        (
          code: Protocol.BackendMessageCode,
          msg: any,
          done: (err?: Error) => void,
        ) => {
          switch (code) {
            case Protocol.BackendMessageCode.NoticeResponse:
              this._emitNotice(msg);
              break;
            case Protocol.BackendMessageCode.CloseComplete:
              // Arrives twice (once per Close) - neither call is terminal.
              break;
            case Protocol.BackendMessageCode.ErrorResponse:
              error = msg;
              break;
            case Protocol.BackendMessageCode.ReadyForQuery:
              intoCon.transactionStatus = msg.status;
              done(error);
              break;
            default:
              done(
                new Error(
                  `Server returned unexpected response message (0x${code.toString(16)})`,
                ),
              );
          }
        },
      );
    } finally {
      intoCon.unref();
    }
    this.emit('close');
    return true;
  }

  protected async _close(): Promise<void> {
    const intoCon = getIntlConnection(this.connection);
    intoCon.ref();
    try {
      const socket = intoCon.socket;
      const closePromise = socket.sendCloseMessage(
        { type: 'S', name: this.name },
        (
          code: Protocol.BackendMessageCode,
          msg: any,
          done: (err?: Error) => void,
        ) => {
          switch (code) {
            case Protocol.BackendMessageCode.NoticeResponse:
              this._emitNotice(msg);
              break;
            case Protocol.BackendMessageCode.CloseComplete:
              done();
              break;
            case Protocol.BackendMessageCode.ErrorResponse:
              done(msg);
              break;
            default:
              done(
                new Error(
                  `Server returned unexpected response message (0x${code.toString(16)})`,
                ),
              );
          }
        },
      );
      const syncPromise = socket.sendSyncMessage(
        (
          code: Protocol.BackendMessageCode,
          msg: any,
          done: (err?: Error) => void,
        ) => {
          switch (code) {
            case Protocol.BackendMessageCode.NoticeResponse:
              this._emitNotice(msg);
              break;
            case Protocol.BackendMessageCode.ReadyForQuery:
              intoCon.transactionStatus = msg.status;
              done();
              break;
            case Protocol.BackendMessageCode.ErrorResponse:
              done(msg);
              break;
            default:
              done(
                new Error(
                  `Server returned unexpected response message (0x${code.toString(16)})`,
                ),
              );
          }
        },
      );
      await Promise.all([closePromise, syncPromise]);
    } finally {
      intoCon.unref();
    }
    this.emit('close');
  }

  /** Calls `close()`, so `await using` closes the statement at the end of the scope. */
  [Symbol.asyncDispose](): Promise<void> {
    return this.close();
  }
}

/** `int2 (21)` - the name when there is one, and always the oid. */
function typeLabel(oid: OID): string {
  const name = DataTypeNames[oid];
  return name ? `${name} (${oid})` : String(oid);
}

/**
 * Runs a prepared statement without publishing it on
 * `postgrejs:statement:execute`.
 *
 * @internal
 */
/* For the statement Connection.query() prepares and runs on its own behalf:
   the query is already published on postgrejs:query, and the same
   statement a second time, as an execution, would count it twice. */
export function runStatement(
  statement: PreparedStatement,
  options: QueryOptions,
): Promise<QueryResult> {
  return statement['_executeUntraced'](options);
}
