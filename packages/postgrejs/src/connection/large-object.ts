import { Readable, Writable } from 'node:stream';
import { DataTypeOIDs } from '../constants.js';
import { BindParam } from './bind-param.js';
import type { Connection } from './connection.js';

/**
 * Open modes, as PostgreSQL's own INV_READ / INV_WRITE constants. Passed
 * as `mode` to `Connection.createLargeObject()` and
 * `Connection.openLargeObject()`.
 */
export const LargeObjectMode = {
  /** Open for reading only. */
  read: 0x00040000,
  /** Open for writing only. */
  write: 0x00020000,
  /** Open for both. */
  readWrite: 0x00060000,
} as const;

/** How a large object's `readable()`/`writable()` move their bytes. */
export interface LargeObjectStreamOptions {
  /**
   * Chunk size, in bytes.
   *
   * For `readable()` each chunk is its own `loread` call of this size, so
   * this trades memory against the number of queries. For `writable()` it
   * is only the stream's `highWaterMark`: each chunk written to the stream
   * is sent as one `lowrite` at the size it arrived, neither split nor
   * merged.
   *
   * @defaultValue 65536
   */
  chunkSize?: number;
}

/**
 * A PostgreSQL large object: binary data stored outside the row it belongs
 * to and reached through a file-like interface, so it can be seeked into
 * and read a piece at a time rather than loaded whole the way a `bytea`
 * column must be. Up to 4TB, against roughly 1GB for `bytea`.
 *
 * ```ts
 * const lo = await connection.createLargeObject();
 * await pipeline(fs.createReadStream('video.mp4'), lo.writable());
 * await lo.close();
 * // keep lo.oid somewhere - a large object belongs to no row
 * ```
 *
 * Obtained from `Connection.createLargeObject()` or
 * `Connection.openLargeObject()`, never constructed directly.
 *
 * The descriptor a large object is opened with only lives as long as the
 * transaction that opened it, so one is started if the connection is not
 * already in one, and close() commits that one - but never a transaction
 * the caller started, which stays theirs to finish.
 *
 * Nothing links the object to a row that names it: deleting the row
 * leaves the data behind, so `Connection.unlinkLargeObject()` has to be
 * called once it is no longer wanted. PostgreSQL ships `vacuumlo` for
 * finding the ones that were missed.
 *
 * After `close()`, `read()`, `write()`, `seek()`, `tell()`, `size()` and
 * `truncate()` throw, and a stream from `readable()` or `writable()`
 * fails with the same error.
 */
export class LargeObject {
  /**
   * What this object is called, and the only way back to it: a large
   * object belongs to no row, so the oid is what a caller stores.
   */
  readonly oid: number;
  protected readonly _connection: Connection;
  protected readonly _fd: number;
  /** True when this object opened the transaction and so should commit it. */
  protected readonly _ownsTransaction: boolean;
  protected _closed = false;

  /**
   * Built by `Connection.createLargeObject()`/`openLargeObject()`, which
   * are what open the descriptor this wraps.
   *
   * @param connection - The connection the descriptor lives on.
   * @param oid - The large object's own identifier.
   * @param fd - The open descriptor, valid for this transaction only.
   * @param ownsTransaction - Whether opening it started the transaction,
   * and so whether `close()` should commit.
   */
  constructor(
    connection: Connection,
    oid: number,
    fd: number,
    ownsTransaction: boolean,
  ) {
    this._connection = connection;
    this.oid = oid;
    this._fd = fd;
    this._ownsTransaction = ownsTransaction;
  }

  /**
   * Reads at most `length` bytes from the current position and moves it
   * past them.
   *
   * @param length - Maximum number of bytes to read.
   * @returns The bytes read. Fewer than `length` does not mean the end
   * was reached; a zero-length `Buffer` does.
   * @throws Error When the object has been closed.
   */
  async read(length: number): Promise<Buffer> {
    this._assertOpen();
    const r = await this._connection.query('select loread($1, $2) as data', {
      params: [
        new BindParam(DataTypeOIDs.int4, this._fd),
        new BindParam(DataTypeOIDs.int4, length),
      ],
    });
    // loread() always returns a (possibly zero-length) bytea, never SQL
    // NULL, so this fallback is a defensive backstop rather than a path
    // real server behavior takes.
    return (r.rows?.[0][0] as Buffer) ?? Buffer.alloc(0);
  }

  /**
   * Writes at the current position and moves it past what was written.
   *
   * @param data - The bytes to write.
   * @returns How many bytes went in.
   * @throws Error When the object has been closed.
   */
  async write(data: Buffer): Promise<number> {
    this._assertOpen();
    const r = await this._connection.query('select lowrite($1, $2) as n', {
      params: [
        new BindParam(DataTypeOIDs.int4, this._fd),
        new BindParam(DataTypeOIDs.bytea, data),
      ],
    });
    return Number(r.rows?.[0][0]);
  }

  /**
   * Moves the read/write position.
   *
   * @param offset - Bytes to seek by (or to, from the start).
   * @param whence - What `offset` counts from: 0 the start, 1 the current
   * position, 2 the end. Defaults to 0.
   * @returns The new position, in bytes from the start.
   * @throws Error When the object has been closed.
   */
  async seek(offset: number | bigint, whence = 0): Promise<bigint> {
    this._assertOpen();
    const r = await this._connection.query(
      'select lo_lseek64($1, $2, $3) as pos',
      {
        params: [
          new BindParam(DataTypeOIDs.int4, this._fd),
          new BindParam(DataTypeOIDs.int8, BigInt(offset)),
          new BindParam(DataTypeOIDs.int4, whence),
        ],
      },
    );
    return BigInt(r.rows?.[0][0]);
  }

  /**
   * The current read/write position.
   *
   * @returns The position, in bytes from the start.
   * @throws Error When the object has been closed.
   */
  async tell(): Promise<bigint> {
    this._assertOpen();
    const r = await this._connection.query('select lo_tell64($1) as pos', {
      params: [new BindParam(DataTypeOIDs.int4, this._fd)],
    });
    return BigInt(r.rows?.[0][0]);
  }

  /**
   * Total size in bytes; leaves the position where it found it.
   *
   * @throws Error When the object has been closed.
   */
  async size(): Promise<bigint> {
    const here = await this.tell();
    const end = await this.seek(0, 2);
    await this.seek(here, 0);
    return end;
  }

  /**
   * Cuts the object down to `length` bytes.
   *
   * @param length - The new size, in bytes.
   * @throws Error When the object has been closed.
   */
  async truncate(length: number | bigint): Promise<void> {
    this._assertOpen();
    await this._connection.query('select lo_truncate64($1, $2)', {
      params: [
        new BindParam(DataTypeOIDs.int4, this._fd),
        new BindParam(DataTypeOIDs.int8, BigInt(length)),
      ],
    });
  }

  /**
   * Reads from the current position to the end as a stream.
   *
   * @param options - `chunkSize`: bytes per `loread`.
   * @returns A Node.js `Readable` of `Buffer` chunks, ending at a
   * zero-length read.
   */
  readable(options?: LargeObjectStreamOptions): Readable {
    const chunkSize = options?.chunkSize || 65536;
    const self = this;
    return new Readable({
      async read() {
        try {
          const chunk = await self.read(chunkSize);
          // A short read is not the end; an empty one is.
          this.push(chunk.length ? chunk : null);
        } catch (e) {
          this.destroy(e as Error);
        }
      },
    });
  }

  /**
   * Writes from the current position onwards as a stream.
   *
   * @param options - `chunkSize`: the stream's `highWaterMark`.
   * @returns A Node.js `Writable` that takes `Buffer` chunks, one
   * `lowrite` per chunk.
   */
  writable(options?: LargeObjectStreamOptions): Writable {
    const self = this;
    return new Writable({
      highWaterMark: options?.chunkSize || 65536,
      write(chunk: Buffer, _encoding, callback) {
        self
          .write(chunk)
          .then(() => callback())
          .catch(callback);
      },
    });
  }

  /**
   * Closes the descriptor, and commits the transaction if this object
   * started it. Safe to call twice.
   */
  async close(): Promise<void> {
    if (this._closed) return;
    this._closed = true;
    await this._connection.query('select lo_close($1)', {
      params: [new BindParam(DataTypeOIDs.int4, this._fd)],
    });
    if (this._ownsTransaction) await this._connection.commit();
  }

  protected _assertOpen(): void {
    if (this._closed)
      throw new Error(`Large object ${this.oid} is already closed`);
  }
}
