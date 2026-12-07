import { FlexyBuffer } from 'flexy-buffer';
import * as os from 'os';

/** How a `SmartBuffer` grows, how far, and when it gives the pages back. */
export interface SmartBufferConfig {
  /**
   * Bytes added at a time when it has to grow.
   *
   * @defaultValue 512
   */
  pageSize?: number;
  /**
   * The most it may ever hold, in bytes.
   *
   * @defaultValue half the machine's total memory, at most 2 GB (2 GB when
   * the total cannot be read)
   */
  maxLength?: number;
  /**
   * Idle milliseconds before the grown capacity is released.
   *
   * @defaultValue 5000
   */
  houseKeepMs?: number;
}

/** The ceiling on `maxSizeFor`, and its answer when there is no machine to measure. */
const HARD_MAX = 1024 * 1024 * 1024 * 2; // 2 GB

/**
 * The most a buffer may ever hold, given how much memory the machine has.
 *
 * @param totalMemory - Bytes of memory, or 0 when that cannot be known.
 * @returns Half of it, at most 2 GB, or 2 GB when it is unknown.
 *
 * @internal
 */
/* `os.totalmem()` answers 0 where there is no machine to ask about:
   measured under Cloudflare's workerd, where `node:os` resolves and
   returns zeros rather than throwing. Taking the minimum of that was a
   maximum size of zero, which worked only because flexy-buffer reads a
   falsy `maxLength` as "use the default" - an accident, and one that
   would have become a buffer refusing every write the day that default
   changed. */
export function maxSizeFor(totalMemory: number): number {
  return totalMemory > 0
    ? Math.min(Math.floor(totalMemory / 2), HARD_MAX)
    : HARD_MAX;
}

/**
 * A growable write buffer for the PostgreSQL wire format.
 *
 * It is flexy-buffer's `FlexyBuffer` plus the two string encodings the
 * protocol uses. You meet it as the `buf` argument of a custom
 * `DataType`'s `encodeBinary()`: write the value's bytes into it. The
 * client writes the length in front of them.
 *
 * @example
 * ```ts
 * const MyInt4Type: DataType = {
 *   ...GlobalTypeMap.get(DataTypeOIDs.int4),
 *   encodeBinary(buf: SmartBuffer, v: number) {
 *     buf.writeInt32BE(v);
 *   },
 * };
 * ```
 */
export class SmartBuffer extends FlexyBuffer {
  static DEFAULT_PAGE_SIZE = 512;
  static DEFAULT_MAX_SIZE = maxSizeFor(
    typeof os.totalmem === 'function' ? os.totalmem() : 0,
  );

  /**
   * Creates an empty buffer.
   *
   * @param cfg - How it grows and when it gives memory back. Each field
   *   falls back to its default when omitted.
   */
  constructor(cfg?: SmartBufferConfig) {
    super({
      pageSize: cfg?.pageSize || SmartBuffer.DEFAULT_PAGE_SIZE,
      maxLength: cfg?.maxLength || SmartBuffer.DEFAULT_MAX_SIZE,
      houseKeepMs: cfg?.houseKeepMs,
    });
  }

  /**
   * Writes a string followed by a NUL byte.
   *
   * @example
   * ```ts
   * buf.writeCString('abc'); // 4
   * ```
   *
   * @param str - The text to write.
   * @param encoding - The text encoding. Defaults to UTF-8.
   * @returns The number of bytes written, the NUL included.
   */
  writeCString(str: string, encoding?: BufferEncoding): number {
    const written = this.writeString(str, encoding);
    return written + this.writeUInt8(0);
  }

  /**
   * Writes a string prefixed with its byte length as a 32-bit integer.
   *
   * A `null` or `undefined` string is written as a length of -1 with no
   * bytes after it, which is how the protocol marks a NULL.
   *
   * @example
   * ```ts
   * buf.writeLString('abc'); // 7
   * buf.writeLString(undefined); // 4
   * ```
   *
   * @param str - The text to write, or nothing for NULL.
   * @param encoding - The text encoding. Defaults to UTF-8.
   * @returns The number of bytes written, the length prefix included.
   */
  writeLString(str?: string, encoding?: BufferEncoding): number {
    if (str == null) return this.writeInt32BE(-1);
    const len = Buffer.byteLength(str, encoding);
    return this.writeInt32BE(len) + this.writeString(str, encoding);
  }
}
