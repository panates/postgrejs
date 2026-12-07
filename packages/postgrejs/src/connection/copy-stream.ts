import { Readable, Writable } from 'node:stream';
import type { DataFormat } from '../constants.js';
import type { DatabaseError } from '../protocol/database-error.js';
import type { CaptureCallback, PgSocket } from '../protocol/pg-socket.js';
import { Protocol } from '../protocol/protocol.js';

const BackendMessageCode = Protocol.BackendMessageCode;

/**
 * A running `COPY ... TO STDOUT`, as a readable stream of the bytes the
 * server sends.
 *
 * You get one from `Connection.copyTo()`. Do not construct it directly.
 * Use it to export a table or query result to a file or another stream
 * without holding it in memory. The bytes are in the format the statement
 * asked for (text, CSV or binary) and are not decoded.
 *
 * Things to know:
 *
 * - Read the stream to the end, or destroy it. Until the copy finishes,
 *   the connection cannot run anything else.
 * - A slow reader pauses the server's output instead of filling memory.
 * - `rowCount` is set before the stream ends.
 * - If you destroy the stream early, `aborted` becomes `true`. The server
 *   still finishes the copy, and the rest of its output is discarded.
 *
 * @example
 * ```ts
 * import fs from 'node:fs';
 * import { pipeline } from 'node:stream/promises';
 *
 * const out = await connection.copyTo('COPY users TO STDOUT (FORMAT csv, HEADER)');
 * await pipeline(out, fs.createWriteStream('users.csv'));
 * out.rowCount; // 1250
 * ```
 */
/* The payload is handed on exactly as it arrived, without a copy. An
   unread stream pauses the socket rather than buffering the export. */
export class CopyToStream extends Readable {
  /** Format of the copy as a whole, from CopyOutResponse. */
  overallFormat?: DataFormat;
  /** Per-column formats, from CopyOutResponse. */
  columnFormats?: DataFormat[];
  /**
   * Rows the server reported for the copy. Set before 'end' is emitted, so
   * it is always readable once the stream has finished.
   */
  rowCount?: number;
  /** Bytes of CopyData received from the server, discarded ones included. */
  bytes = 0;
  /**
   * True once the stream was destroyed by its consumer before the copy
   * finished. The server still completes the copy; what it sends from then
   * on is discarded.
   */
  aborted = false;
  protected readonly _socket: PgSocket;
  protected _error?: Error;
  protected _started?: (err?: Error) => void;
  protected _discarding = false;
  protected _settled = false;
  protected _paused = false;

  /**
   * Made by `Connection.copyTo()` and `copyFrom()`; an application does not call it.
   *
   * @param socket - The socket the copy is running on.
   * @internal
   */
  constructor(socket: PgSocket) {
    super();
    this._socket = socket;
  }

  /**
   * Handles the copy's backend messages. Passed straight to
   * PgSocket.sendQueryMessage() by IntlConnection.copyTo().
   *
   * @internal
   */
  readonly capture: CaptureCallback = (code, msg, done) => {
    switch (code) {
      case BackendMessageCode.CopyOutResponse:
        this.overallFormat = msg.overallFormat;
        this.columnFormats = msg.columnFormats;
        this._started?.();
        this._started = undefined;
        break;
      case BackendMessageCode.CopyData:
        this.bytes += msg.data.length;
        if (this._discarding) break;
        if (!this.push(msg.data) && !this._paused) {
          this._paused = true;
          this._socket.pause();
        }
        break;
      case BackendMessageCode.CopyDone:
        break;
      case BackendMessageCode.CommandComplete:
        this.rowCount = msg.rowCount;
        break;
      case BackendMessageCode.ErrorResponse:
        this._error = msg as DatabaseError;
        break;
      case BackendMessageCode.ReadyForQuery:
        this._finish(done);
        break;
      default:
        if (!this._error && !this.overallFormat)
          this._error = new Error(
            'Statement did not start a COPY TO STDOUT - use query() or execute() instead',
          );
        break;
    }
  };

  /**
   * Resolves once the server has started the copy, and rejects if it
   * never does.
   *
   * `Connection.copyTo()` already waits for this before it returns the
   * stream, so a later call resolves at once.
   */
  waitStarted(): Promise<void> {
    if (this.overallFormat != null) return Promise.resolve();
    if (this._error) return Promise.reject(this._error);
    return new Promise((resolve, reject) => {
      this._started = (err?: Error) => (err ? reject(err) : resolve());
    });
  }

  /**
   * Reports a failure that happened outside the message flow (the socket
   * dying, say). A no-op once the copy has already settled, so the normal
   * error path is never reported twice.
   *
   * @internal
   */
  fail(err: Error): void {
    if (this._settled) return;
    this._settled = true;
    this._error = this._error || err;
    const started = this._started;
    this._started = undefined;
    if (started) started(this._error);
    else if (!this.destroyed) this.destroy(this._error);
  }

  override _read(): void {
    if (!this._paused) return;
    this._paused = false;
    this._socket.resume();
  }

  override _destroy(
    err: Error | null,
    callback: (err?: Error | null) => void,
  ): void {
    // Not when the copy itself ended it: _finish() and fail() settle first.
    if (!this._settled) this.aborted = true;
    this._discarding = true;
    this._paused = false;
    this._socket.resume();
    callback(err);
  }

  protected _finish(done: (err?: Error) => void): void {
    this._settled = true;
    const err = this._error;
    const started = this._started;
    this._started = undefined;
    done(err);
    if (started) {
      started(err || new Error('Copy ended before it started'));
      return;
    }
    if (this._discarding) return;
    if (err) this.destroy(err);
    else this.push(null);
  }
}

/**
 * A running `COPY ... FROM STDIN`, as a writable stream to the server.
 *
 * You get one from `Connection.copyFrom()`, once the server is ready for
 * data. Do not construct it directly. Use it to load data that is already
 * in the format the statement names, such as a CSV file. To load
 * JavaScript values, `Connection.copyFromRows()` does the encoding for
 * you.
 *
 * Things to know:
 *
 * - Whatever you write is sent unchanged, so it must match the
 *   statement's `FORMAT`.
 * - `finish` means the server accepted the whole copy, not only that the
 *   last byte was sent. `rowCount` is set by then.
 * - Destroying the stream cancels the copy and leaves the connection
 *   usable. `pipeline()` does this when the source fails.
 *
 * @example
 * ```ts
 * import fs from 'node:fs';
 * import { pipeline } from 'node:stream/promises';
 *
 * const inp = await connection.copyFrom('COPY users FROM STDIN (FORMAT csv)');
 * await pipeline(fs.createReadStream('users.csv'), inp);
 * inp.rowCount; // 1250
 * ```
 */
/* Written chunks go out as CopyData without being copied. 'finish' waits
   for CommandComplete rather than for the last byte to leave. Destroying
   sends CopyFail, so the connection is not left waiting for data. */
export class CopyFromStream extends Writable {
  /** Rows the server accepted. Set before 'finish' is emitted. */
  rowCount?: number;
  /** Bytes of CopyData sent to the server. */
  bytes = 0;
  protected readonly _socket: PgSocket;
  protected _error?: Error;
  protected _started?: (err?: Error) => void;
  protected _isStarted = false;
  protected _completed?: (err?: Error) => void;
  protected _copyEnded = false;
  protected _settled = false;

  /**
   * Made by `Connection.copyTo()` and `copyFrom()`; an application does not call it.
   *
   * @param socket - The socket the copy is running on.
   * @internal
   */
  constructor(socket: PgSocket) {
    super();
    this._socket = socket;
  }

  /**
   * Handles the copy's backend messages. Passed straight to
   * PgSocket.sendQueryMessage() by IntlConnection.copyFrom().
   *
   * @internal
   */
  readonly capture: CaptureCallback = (code, msg, done) => {
    switch (code) {
      case BackendMessageCode.CopyInResponse:
        this._isStarted = true;
        this._started?.();
        this._started = undefined;
        break;
      case BackendMessageCode.CommandComplete:
        this.rowCount = msg.rowCount;
        break;
      case BackendMessageCode.ErrorResponse:
        this._error = msg as DatabaseError;
        if (!this._copyEnded && !this.destroyed) this.destroy(this._error);
        break;
      case BackendMessageCode.ReadyForQuery:
        this._finish(done);
        break;
      default:
        if (!this._error && !this._copyEnded && this._started)
          this._error = new Error(
            'Statement did not start a COPY FROM STDIN - use query() or execute() instead',
          );
        break;
    }
  };

  /**
   * Resolves once the server is ready for data, and rejects if it never
   * asks for any.
   *
   * `Connection.copyFrom()` already waits for this before it returns the
   * stream, so a later call resolves at once.
   */
  waitStarted(): Promise<void> {
    if (this._isStarted) return Promise.resolve();
    if (this._error) return Promise.reject(this._error);
    return new Promise((resolve, reject) => {
      this._started = (err?: Error) => (err ? reject(err) : resolve());
    });
  }

  /**
   * See CopyToStream.fail().
   *
   * @internal
   */
  fail(err: Error): void {
    if (this._settled) return;
    this._settled = true;
    this._error = this._error || err;
    const started = this._started;
    this._started = undefined;
    const completed = this._completed;
    this._completed = undefined;
    if (started) started(this._error);
    else if (completed) completed(this._error);
    else if (!this.destroyed) this.destroy(this._error);
  }

  override _write(
    chunk: Buffer,
    encoding: BufferEncoding,
    callback: (err?: Error | null) => void,
  ): void {
    if (this._error) return callback(this._error);
    const data = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk, encoding);
    this.bytes += data.length;
    this._socket.sendCopyData(data, callback);
  }

  override _final(callback: (err?: Error | null) => void): void {
    if (this._error) return callback(this._error);
    this._copyEnded = true;
    this._socket.sendCopyDone();
    this._completed = callback;
  }

  override _destroy(
    err: Error | null,
    callback: (err?: Error | null) => void,
  ): void {
    if (this._copyEnded) return callback(err);
    this._copyEnded = true;
    this._socket.sendCopyFail(err ? err.message : 'aborted by client');
    callback(err);
  }

  protected _finish(done: (err?: Error) => void): void {
    this._settled = true;
    const err = this._error;
    const started = this._started;
    this._started = undefined;
    const completed = this._completed;
    this._completed = undefined;
    done(err);
    if (started)
      return started(err || new Error('Copy ended before it started'));
    if (completed) return completed(err);
    if (err && !this.destroyed) this.destroy(err);
  }
}
