import { DataTypeNames, DataTypeOIDs } from '../constants.js';
import { GlobalTypeMap } from '../data-type-map.js';
import type { BatchResult } from '../interfaces/batch-result.js';
import type { FieldInfo } from '../interfaces/field-info.js';
import type { PreparedStatementEvents } from '../interfaces/prepared-statement-events.js';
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
import { getIntlConnection, ignoreConnectionLoss } from './intl-connection.js';
import { Portal } from './portal.js';

let statementCounter = 0;
let portalCounter = 0;

/**
 * A statement the server parses once and runs as many times as you like.
 *
 * Use it for a statement that runs many times, such as inside a loop: the
 * server parses and plans it once instead of on every run. Get one from
 * `Connection.prepare()` or `Pool.prepare()`. To run it with many
 * parameter sets in one round trip, use `executeBatch()`.
 *
 * Things to know:
 *
 * - It must be closed. It holds a name on the server until `close()`, and
 *   one from a `Pool` also holds a pooled connection.
 * - `await using` closes it at the end of the scope.
 * - Its events and their arguments are listed in `PreparedStatementEvents`.
 *
 * @example
 * ```ts
 * await using statement = await connection.prepare(
 *   'update customers set city = $1 where id = $2',
 * );
 * await statement.execute({ params: ['Berlin', 1] });
 * await statement.execute({ params: ['Paris', 2] });
 * ```
 */
/* Each execute() costs a Bind and an Execute instead of a full Parse. */
export class PreparedStatement
  extends SafeEventEmitter<PreparedStatementEvents>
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
   * Not called by user code. `Connection.prepare()` or `Pool.prepare()`
   * creates the statement. The constructor only builds the object and
   * sends nothing to the server.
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
   * Prepares a statement on the server and returns it.
   *
   * Call `Connection.prepare()` instead, which calls this.
   *
   * @param connection - The connection to prepare on.
   * @param sql - The statement text.
   * @param options - Declared parameter types.
   * @returns The prepared statement.
   * @throws DatabaseError When the server refuses to parse it.
   */
  /* Parses and describes the statement in one round trip, so the first
     execute() already knows what its columns are. */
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
   * The parameter types the caller declared at `prepare()`, if any.
   * `resolvedParamTypes` is what the server made of them.
   */
  get paramTypes(): Maybe<Maybe<OID>[]> {
    return this._paramTypes;
  }

  /**
   * The type the server chose for each parameter, in order, which may
   * differ from `paramTypes`. Use it to pick the OID for
   * `new BindParam(oid, value)`. `undefined` until the statement is
   * prepared.
   */
  /* A parameter with no declared type is resolved from where it appears:
     the column it goes into, the operator beside it, the function it is
     passed to. The value is never looked at, so this does not change
     between executions. `select $1` resolves to text, which is why an array
     there comes back as an array literal. Naming the OID gets the binary
     encoding a large numeric array gives up when sent untyped (see
     isUnspecifiedParam). */
  get resolvedParamTypes(): Maybe<OID[]> {
    return this._resolvedParamTypes;
  }

  /**
   * Runs the statement once, with one set of parameters.
   *
   * It takes the same options as `Connection.query()`: `params`, row
   * shape, type mapping, `cursor`, `signal` and the rest. To run many
   * parameter sets at once, use `executeBatch()`.
   *
   * Things to know:
   *
   * - A `BindParam` in `params` cannot change the parameter's type, which
   *   was fixed at `prepare()`. One naming the same type is accepted;
   *   one naming another type is an error.
   * - With `cursor: true`, the result carries a `Cursor`. The statement
   *   then stays open on the server until that cursor is closed too.
   *
   * @example
   * ```ts
   * const statement = await connection.prepare(
   *   'select id, name from users where team_id = $1',
   * );
   * const result = await statement.execute({ params: [3] });
   * result.rows; // [[1, 'Ada'], [4, 'Linus']]
   * await statement.close();
   * ```
   *
   * @param options - Parameters and how to read the result.
   * @returns The rows, the command tag, and what the columns were.
   * @throws DatabaseError When the server refuses the execution.
   * @throws `TypeError` When a `BindParam` names a type other than the
   * one this statement has for that parameter.
   */
  /* Not async itself, so that the untraced path hands back the promise
     unchanged.

     A BindParam is unwrapped to its value. The type it is checked against
     is the one declared in paramTypes, or else resolvedParamTypes. The
     same rule holds for every set of executeBatch(). */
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
   * Runs this statement once per parameter set, all in one round trip.
   *
   * Use it to run the same statement with many sets of parameters, such as
   * bulk updates. It is much faster than a loop of `execute()` calls. For a
   * bulk INSERT, `connection.copyFrom()` is faster still. To run several
   * different statements in one round trip, use `Connection.pipeline()`.
   *
   * Things to know:
   *
   * - The whole batch runs in one transaction, unless one is already open.
   *   It commits or rolls back as a whole.
   * - If a set fails, the sets after it do not run. The error's
   *   `failedIndex` says which set failed, and its `batchResults` holds
   *   the results of the sets that completed.
   * - Results come back in the order of the sets.
   * - Rows a set returns are decoded into its `rows`, as `execute()` would
   *   decode them.
   * - `fetchCount` and `cursor` do not apply: every set runs to the end.
   * - An empty array returns an empty result without contacting the
   *   server.
   *
   * @example
   * ```ts
   * const st = await connection.prepare('update users set name = $1 where id = $2');
   * const batch = await st.executeBatch([
   *   ['John', 1],
   *   ['Jane', 2],
   *   ['Bob', 3],
   * ]);
   * batch.results.map(r => r.rowsAffected); // [1, 1, 0]
   * batch.totalRowsAffected; // 2
   * ```
   *
   * @param paramSets - One array of bind parameters per run.
   * @param options - Applied to every set: the same options `execute()`
   *   takes, minus `fetchCount` and `cursor`.
   * @returns One result per set, in order, and the sum of their affected
   * rows.
   * @throws DatabaseError When the server rejects a set. Its `failedIndex`
   * and `batchResults` say which set failed and what completed before it.
   * @throws `TypeError` When `paramSets` is not an array, or a `BindParam`
   * names a type other than the one this statement has for that
   * parameter.
   * @throws Error When `options.cursor` is set.
   */
  /* Not async itself, for the reason given on execute(). The checks run
     inside the traced call, so a rejected argument shows up on the span.

     Every Bind/Execute is sent before any reply is waited for, and a
     single Sync closes the lot. Three things follow from that Sync:

     - Speed. A Sync per set makes the server close an implicit
       transaction and answer ReadyForQuery every time. Collapsing that to
       one turned 1000 updates from 194ms (pipelined execute() calls) into
       21ms locally, with socket reads dropping from 972 to 3.
     - One transaction, unlike N separate execute() calls, where each
       commits on its own.
     - A failing set stops the rest: PostgreSQL discards everything
       between an error and the Sync.

     Every set runs the same statement, so results map to sets by
     position. fetchCount does not apply because a portal suspended
     mid-batch would break that mapping; each set runs to completion and
     buffers its rows. cursor is refused for the same reason: no portal is
     left to fetch from.

     For bulk updates of one shape, a single UPDATE ... FROM (VALUES ...)
     beats this, at the cost of PostgreSQL's 65535-parameter ceiling. This
     is the general answer when neither that nor copyFrom() fits. */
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
        await intlCon.rollbackStatement(this._onErrorSavePoint, e);
      }
      throw e;
    }
  }

  /**
   * Closes the statement on the server. A statement from a pool also gives
   * its connection back.
   *
   * Things to know:
   *
   * - A `Cursor` from `execute({ cursor: true })` keeps the statement
   *   open. The statement really closes only once every such cursor is
   *   closed as well, and `close` is emitted then.
   * - Calling it again after the statement has closed does nothing.
   */
  /* Each cursor holds a reference to the statement alongside the
     caller's own; the server-side statement goes when the last one is
     dropped. */
  async close(): Promise<void> {
    if (this._closed) return;
    --this._refCount;
    if (this._refCount > 0) return;
    this._closed = true;
    await this._close();
  }

  /**
   * Asks the server to cancel whatever this statement's connection is
   * running right now.
   *
   * Prefer the per-call `signal` option, which reports the abort to the
   * caller that asked for it. See `Connection.cancel()`.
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
      const closing = socket.sendClosePortalAndStatementMessages(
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
      await ignoreConnectionLoss(intoCon, closing);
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
      await ignoreConnectionLoss(
        intoCon,
        Promise.all([closePromise, syncPromise]),
      );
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
