import { ConnectionState } from '../constants.js';
import type { ConnectionConfiguration } from '../interfaces/database-connection-params.js';
import type { CaptureCallback } from '../protocol/pg-socket.js';
import {
  formatLsn,
  PgOutputDecoder,
  type PgOutputMessage,
  type PgOutputRelation,
  type TupleValues,
} from '../protocol/pgoutput.js';
import { Protocol } from '../protocol/protocol.js';
import { SafeEventEmitter } from '../safe-event-emitter.js';
import { escapeLiteral } from '../util/escape-literal.js';
import { IntlConnection } from './intl-connection.js';

const PG_EPOCH_MS = Date.UTC(2000, 0, 1);
const DEFAULT_KEEPALIVE_MS = 10000;

/** What happened to a row, as the replication stream reports it. */
export type ChangeCommand = 'insert' | 'update' | 'delete' | 'truncate';

/** One row change, decoded from the `pgoutput` stream. */
export interface Change {
  /** Which of the four it was. */
  command: ChangeCommand;
  /** Schema-qualified, e.g. `public.users`. */
  table: string;
  /** The schema on its own, for a caller who does not want it qualified. */
  schema: string;
  /** The table's own description, as the stream declared it. */
  relation: PgOutputRelation;
  /** The row after the change; absent for delete and truncate. */
  row?: TupleValues;
  /**
   * The row before the change, for update and delete. How much of it is
   * present depends on the table's REPLICA IDENTITY - by default only the
   * primary key.
   */
  oldRow?: TupleValues;
  /** Where this change sits in the write-ahead log. */
  lsn: bigint;
  /** Commit time of the transaction it belongs to. */
  timestamp?: Date;
}

/**
 * How to subscribe: everything a connection takes, plus which
 * publication to follow and which slot to follow it in.
 */
export interface LogicalReplicationOptions extends ConnectionConfiguration {
  /** Publication(s) to subscribe to; they must already exist on the server. */
  publication: string | string[];
  /**
   * Replication slot name. Without one, `start()` creates a temporary slot
   * with a random `postgrejs_` name. A named slot must already exist,
   * unless `permanent` is `false`, which creates a temporary one.
   *
   * @defaultValue a random `postgrejs_*` name
   */
  /* A slot makes the server keep WAL until it is confirmed, which is why
     the default is temporary, dropped when the connection ends. A permanent
     slot keeps WAL piling up until it is read or dropped - which is how a
     disk fills. */
  slot?: string;
  /**
   * Keep the slot after disconnecting, so a later subscription can resume.
   * With no `slot` name the slot gets a random name: read it from
   * `LogicalReplication.slot`. For a named slot, unset expects it to exist
   * and `false` creates a temporary one.
   *
   * @defaultValue false
   */
  permanent?: boolean;
  /**
   * Only these commands are yielded: any of `'insert'`, `'update'`,
   * `'delete'` and `'truncate'`. All four when unset.
   */
  commands?: ChangeCommand[];
  /** Only these tables, as `users` or `public.users`. */
  tables?: string[];
  /** Anything the two above cannot express. */
  filter?: (change: Change) => boolean;
  /**
   * How often to tell the server where we are, in ms.
   *
   * @defaultValue 10000
   */
  keepAliveIntervalMs?: number;
}

/**
 * Streams row changes (insert, update, delete, truncate) out of PostgreSQL
 * as they are committed.
 *
 * Use it to react to changes in the database, such as keeping a search
 * index or a cache in sync. It reads a publication through PostgreSQL's
 * logical replication. For simple signals sent from your own SQL,
 * `LISTEN`/`NOTIFY` through `Connection.listen()` is lighter.
 *
 * Things to know:
 *
 * - It opens its own connection. You do not pass it one.
 * - The publication must already exist on the server.
 * - The loop body controls the pace: nothing more is read while it runs,
 *   so a slow consumer slows the stream instead of filling memory.
 * - Each change is confirmed to the server when the next one is pulled.
 *   If the consumer crashes, that change comes again on the next run
 *   instead of being lost. You do not have to confirm anything yourself.
 * - Leaving the loop, by `break`, by throwing, or by `close()`, ends the
 *   subscription.
 *
 * @example
 * ```ts
 * import { LogicalReplication } from 'postgrejs';
 *
 * const sub = new LogicalReplication({
 *   host: 'localhost',
 *   database: 'mydb',
 *   publication: 'my_pub',
 *   tables: ['public.users'],
 * });
 * for await (const change of sub) {
 *   if (change.command === 'insert') await index.add(change.row);
 *   if (change.command === 'delete') await index.remove(change.oldRow);
 * }
 * ```
 */
/* It owns its own connection rather than borrowing one: a connection that
   has run START_REPLICATION is in a streaming mode it never leaves, so none
   of Connection's own API would work on it afterwards.

   Backpressure: nothing is read from the socket while the loop body is
   running. */
export class LogicalReplication extends SafeEventEmitter {
  /** What this subscription was built with. */
  readonly options: LogicalReplicationOptions;
  protected _intlCon?: IntlConnection;
  protected readonly _decoder = new PgOutputDecoder();
  protected readonly _queue: Change[] = [];
  protected _waiting?: (value: void) => void;
  protected _finished = false;
  protected _error?: Error;
  protected _slotName: string;
  protected _slotCreated = false;
  protected _keepAliveTimer?: NodeJS.Timeout;
  protected _receivedLsn = 0n;
  protected _confirmedLsn = 0n;
  protected _pendingLsn = 0n;
  protected _commitTime?: Date;
  protected _streamDone?: Promise<any>;

  /**
   * Creates the subscription. Nothing connects until `start()` or the
   * first iteration.
   *
   * @param options - The publication to follow, the slot to follow it in,
   * and how to reach the server.
   * @throws TypeError When no publication is named.
   */
  constructor(options: LogicalReplicationOptions) {
    super();
    if (!options.publication)
      throw new TypeError('LogicalReplication requires a publication');
    this.options = options;
    this._slotName =
      options.slot ||
      'postgrejs_' + Math.random().toString(36).substring(2, 10);
  }

  /** The slot this subscription is reading from. */
  get slot(): string {
    return this._slotName;
  }

  /**
   * The last position confirmed to the server, in PostgreSQL's `X/X` LSN
   * notation (e.g. `0/16B3748`).
   */
  get confirmedLsn(): string {
    return formatLsn(this._confirmedLsn);
  }

  /**
   * Opens the connection, creates the slot if needed, and starts
   * streaming.
   *
   * You rarely need it: a `for await` loop over the subscription calls it
   * on its own. Call it to start streaming before the loop begins, or to
   * learn early that the connection or slot fails. Calling it again does
   * nothing.
   *
   * @example
   * ```ts
   * const sub = new LogicalReplication({ ...config, publication: 'my_pub' });
   * await sub.start(); // fails here if the slot cannot be created
   * for await (const change of sub) handle(change);
   * ```
   */
  async start(): Promise<void> {
    if (this._intlCon) return;
    const intlCon = (this._intlCon = new IntlConnection({
      ...this.options,
      replication: 'database',
    }));
    await intlCon.connect();

    if (!this.options.slot || this.options.permanent === false) {
      await intlCon.execute(
        `CREATE_REPLICATION_SLOT ${this._slotName}` +
          (this.options.permanent ? '' : ' TEMPORARY') +
          ' LOGICAL pgoutput',
      );
      this._slotCreated = true;
    }

    const publications = (
      Array.isArray(this.options.publication)
        ? this.options.publication
        : [this.options.publication]
    ).join(',');
    const sql =
      `START_REPLICATION SLOT ${this._slotName} LOGICAL 0/0 ` +
      `(proto_version '1', publication_names ${escapeLiteral(publications)})`;

    // Deliberately not awaited here: this resolves only when streaming
    // ends. Stored so close() can wait for it after asking the server to
    // stop, rather than sending a new query while COPY BOTH is still active.
    this._streamDone = intlCon.socket
      .sendQueryMessage(sql, this._capture)
      .catch(err => this._fail(err));

    this._keepAliveTimer = setInterval(
      () => this._sendStatus(false),
      this.options.keepAliveIntervalMs || DEFAULT_KEEPALIVE_MS,
    );
    this._keepAliveTimer.unref();
  }

  /**
   * Ends the subscription and closes its connection.
   *
   * A temporary slot that `start()` created is dropped. A permanent slot
   * is kept, so a later subscription can resume from where this one
   * confirmed. A `for await` loop calls this when it ends.
   */
  async close(): Promise<void> {
    const wasStreaming = !this._finished;
    this._finished = true;
    this._wake();
    if (this._keepAliveTimer) clearInterval(this._keepAliveTimer);
    this._keepAliveTimer = undefined;
    const intlCon = this._intlCon;
    this._intlCon = undefined;
    if (!intlCon) return;
    if (wasStreaming && intlCon.state === ConnectionState.READY) {
      // Still mid-COPY-BOTH: a new Query message (like the DROP below) is
      // invalid until the server has acknowledged the end of streaming and
      // returned to normal command processing. A paused socket (from
      // backpressure) would never see that acknowledgment at all.
      intlCon.socket.resume();
      intlCon.socket.sendCopyDone();
      await this._streamDone?.catch(() => undefined);
    }
    // Only a temporary slot this subscription made is dropped here - the
    // server would drop it with the connection anyway. A permanent one is
    // kept, which is what asking for `permanent` means.
    if (
      this._slotCreated &&
      !this.options.permanent &&
      intlCon.state === ConnectionState.READY
    ) {
      await intlCon
        .execute(`DROP_REPLICATION_SLOT ${this._slotName}`)
        .catch(() => undefined);
    }
    await intlCon.close().catch(() => undefined);
  }

  /**
   * Confirms to the server every change up to the last one handed out.
   *
   * You rarely need it: each change is confirmed when the next one is
   * pulled. Call it to confirm the current change sooner, such as before
   * a long pause in the loop.
   *
   * @example
   * ```ts
   * for await (const change of sub) {
   *   await save(change);
   *   await sub.ack(); // confirmed now, not when the next change arrives
   * }
   * ```
   */
  async ack(): Promise<void> {
    this._confirmedLsn = this._pendingLsn;
    this._sendStatus(false);
  }

  /**
   * Yields each `Change` as it arrives.
   *
   * Calls `start()` first if the subscription has not been started, and
   * `close()` when the loop ends for any reason.
   *
   * @throws DatabaseError When the server ends the stream with an error.
   * @throws Error When the connection fails; the subscription is closed
   * either way.
   */
  async *[Symbol.asyncIterator](): AsyncIterableIterator<Change> {
    await this.start();
    try {
      while (true) {
        if (this._error) throw this._error;
        const change = this._queue.shift();
        if (change) {
          this._confirmedLsn = this._pendingLsn;
          this._pendingLsn = change.lsn;
          yield change;
          continue;
        }
        if (this._finished) return;
        this._resume();
        await new Promise<void>(resolve => (this._waiting = resolve));
      }
    } finally {
      await this.close();
    }
  }

  protected readonly _capture: CaptureCallback = (code, msg, done) => {
    switch (code) {
      case Protocol.BackendMessageCode.CopyBothResponse:
        break;
      case Protocol.BackendMessageCode.CopyData:
        this._handleCopyData(msg.data);
        break;
      case Protocol.BackendMessageCode.ErrorResponse:
        this._error = msg;
        break;
      case Protocol.BackendMessageCode.ReadyForQuery:
        this._finished = true;
        done(undefined);
        this._wake();
        break;
      default:
        break;
    }
  };

  protected _handleCopyData(data: Buffer): void {
    const kind = String.fromCharCode(data[0]);
    if (kind === 'k') {
      this._receivedLsn = data.readBigUInt64BE(1);
      if (data[17] === 1) this._sendStatus(false);
      return;
    }
    if (kind !== 'w') return; // XLogData is the only other thing sent here
    const walStart = data.readBigUInt64BE(1);
    this._receivedLsn = data.readBigUInt64BE(9);
    const message = this._decoder.decode(data.subarray(25));
    const changes = this._toChanges(message, walStart);
    if (!changes.length) return;
    this._queue.push(...changes);
    if (this._queue.length > 1) this._intlCon?.socket.pause();
    this._wake();
  }

  /**
   * Turns one decoded message into the changes it represents - none for
   * bookkeeping messages, one for a row change, and one per table for a
   * truncate, so that a `tables` filter behaves the same way there.
   */
  protected _toChanges(message: PgOutputMessage, lsn: bigint): Change[] {
    let change: Change | undefined;
    switch (message.kind) {
      case 'begin':
        // Begin carries the commit time and arrives ahead of the
        // transaction's rows; Commit repeats it only after them.
        this._commitTime = message.commitTime;
        return [];
      case 'insert':
        change = this._build('insert', message.relation, lsn, message.row);
        break;
      case 'update':
        change = this._build(
          'update',
          message.relation,
          lsn,
          message.row,
          message.oldRow,
        );
        break;
      case 'delete':
        change = this._build(
          'delete',
          message.relation,
          lsn,
          undefined,
          message.oldRow,
        );
        break;
      case 'truncate':
        return message.relations
          .map(relation => this._build('truncate', relation, lsn))
          .filter(c => this._accepts(c));
      default:
        return [];
    }
    return this._accepts(change) ? [change] : [];
  }

  protected _build(
    command: ChangeCommand,
    relation: PgOutputRelation,
    lsn: bigint,
    row?: TupleValues,
    oldRow?: TupleValues,
  ): Change {
    return {
      command,
      relation,
      schema: relation.schema,
      table: `${relation.schema}.${relation.name}`,
      row,
      oldRow,
      lsn,
      timestamp: this._commitTime,
    };
  }

  /** Client-side filtering, on top of whatever the publication already limits. */
  protected _accepts(change: Change): boolean {
    const { commands, tables, filter } = this.options;
    if (commands && !commands.includes(change.command)) return false;
    if (
      tables &&
      !tables.some(t => t === change.table || t === change.relation.name)
    )
      return false;
    if (filter && !filter(change)) return false;
    return true;
  }

  /** Standby status update: where we have written, flushed and applied. */
  protected _sendStatus(replyRequested: boolean): void {
    const socket = this._intlCon?.socket;
    if (!socket) return;
    const buf = Buffer.allocUnsafe(34);
    buf[0] = 0x72; // 'r'
    buf.writeBigUInt64BE(this._receivedLsn, 1);
    buf.writeBigUInt64BE(this._confirmedLsn, 9);
    buf.writeBigUInt64BE(this._confirmedLsn, 17);
    buf.writeBigInt64BE(BigInt(Date.now() - PG_EPOCH_MS) * 1000n, 25);
    buf[33] = replyRequested ? 1 : 0;
    socket.sendCopyData(buf);
  }

  protected _resume(): void {
    this._intlCon?.socket.resume();
  }

  protected _wake(): void {
    const waiting = this._waiting;
    this._waiting = undefined;
    waiting?.();
  }

  protected _fail(err: Error): void {
    this._error = this._error || err;
    this._finished = true;
    this._wake();
  }
}
