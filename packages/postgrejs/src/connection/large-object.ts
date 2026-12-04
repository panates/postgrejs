import { Readable, Writable } from 'node:stream';
import { DataTypeOIDs } from '../constants.js';
import { BindParam } from './bind-param.js';
import type { Connection } from './connection.js';

/**
 * The modes a large object can be opened in. Pass one as `mode` to
 * `Connection.createLargeObject()` or `Connection.openLargeObject()`.
 *
 * @example
 * ```ts
 * const lo = await connection.openLargeObject(oid, LargeObjectMode.readWrite);
 * ```
 */
/* The values are PostgreSQL's own INV_READ / INV_WRITE constants. */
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
 * An open PostgreSQL large object: binary data stored outside any row,
 * read and written like a file.
 *
 * Use a large object for binary data too big to load at once, such as
 * video or backups. You can seek into it and read or write a piece at a
 * time, and it holds up to 4TB. For smaller data that is always read
 * whole, a `bytea` column (up to about 1GB) is simpler.
 *
 * Get one from `Connection.createLargeObject()` or
 * `Connection.openLargeObject()`. Do not construct it directly.
 *
 * Things to know:
 *
 * - It works only inside a transaction. If the connection is not in one,
 *   opening the object starts one, and `close()` commits it.
 * - A transaction you started yourself is never committed by `close()`.
 *   It stays yours to finish.
 * - Nothing links the object to a row: deleting the row leaves the data
 *   behind. Call `Connection.unlinkLargeObject()` when it is no longer
 *   needed. PostgreSQL's `vacuumlo` tool finds the ones that were missed.
 * - Store `oid` somewhere. It is the only way back to the object.
 * - After `close()`, `read()`, `write()`, `seek()`, `tell()`, `size()`
 *   and `truncate()` throw, and a stream from `readable()` or
 *   `writable()` fails with the same error.
 *
 * @example
 * ```ts
 * import fs from 'node:fs';
 * import { pipeline } from 'node:stream/promises';
 *
 * const lo = await connection.createLargeObject();
 * await pipeline(fs.createReadStream('video.mp4'), lo.writable());
 * await lo.close();
 * await connection.query('insert into videos (data_oid) values ($1)', {
 *   params: [lo.oid],
 * });
 * ```
 */
/* The descriptor the object is opened with only lives as long as the
   transaction that opened it, which is why one is started when needed. */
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
   * Not called by user code. `Connection.createLargeObject()` and
   * `Connection.openLargeObject()` open the object and create this.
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
   * Reads at most `length` bytes from the current position, and moves the
   * position past them.
   *
   * Use it for random access, together with `seek()`. To read the rest of
   * the object as a stream, use `readable()`.
   *
   * @example
   * ```ts
   * const lo = await connection.openLargeObject(oid);
   * await lo.seek(1024);
   * const header = await lo.read(64);
   * await lo.close();
   * ```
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
   * Writes bytes at the current position, and moves the position past
   * them.
   *
   * To write a stream of data, use `writable()`.
   *
   * @example
   * ```ts
   * const lo = await connection.openLargeObject(oid, LargeObjectMode.write);
   * await lo.seek(0, 2); // go to the end
   * await lo.write(Buffer.from('appended'));
   * await lo.close();
   * ```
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
   * @example
   * ```ts
   * await lo.seek(100); // 100 bytes from the start
   * await lo.seek(-10, 2); // 10 bytes before the end
   * ```
   *
   * @param offset - How many bytes to move, counted from `whence`.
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
   * Returns the total size in bytes. The position stays where it was.
   *
   * @returns The size, in bytes.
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
   * Returns a stream that reads from the current position to the end.
   *
   * Use it to copy the object somewhere else, such as a file or an HTTP
   * response, without holding it all in memory. Each chunk is one query to
   * the server, so a larger `chunkSize` means fewer queries and more
   * memory.
   *
   * @example
   * ```ts
   * import fs from 'node:fs';
   * import { pipeline } from 'node:stream/promises';
   *
   * const lo = await connection.openLargeObject(oid);
   * await pipeline(lo.readable(), fs.createWriteStream('video.mp4'));
   * await lo.close();
   * ```
   *
   * @param options - `chunkSize`: bytes per read.
   * @returns A Node.js `Readable` of `Buffer` chunks.
   */
  /* Each chunk is one loread call; the stream ends at a zero-length
     read. */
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
   * Returns a stream that writes from the current position onwards.
   *
   * Use it to fill the object from a file or another stream without
   * holding the data in memory. Each chunk written is sent as one query,
   * at the size it arrived.
   *
   * @example
   * ```ts
   * import fs from 'node:fs';
   * import { pipeline } from 'node:stream/promises';
   *
   * const lo = await connection.createLargeObject();
   * await pipeline(fs.createReadStream('backup.tar'), lo.writable());
   * await lo.close();
   * ```
   *
   * @param options - `chunkSize`: the stream's `highWaterMark`.
   * @returns A Node.js `Writable` that takes `Buffer` chunks.
   */
  /* One lowrite per chunk; chunks are neither split nor merged. */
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
   * Closes the object, and commits the transaction if opening the object
   * started it. Calling it again does nothing.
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
