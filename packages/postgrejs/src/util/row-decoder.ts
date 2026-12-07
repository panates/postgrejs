import type { DataMappingOptions } from '../interfaces/data-mapping-options.js';
import type { FieldInfo } from '../interfaces/field-info.js';
import type { AnyParseFunction } from '../types.js';
import { parseObjectRow, parseRow } from './parse-row.js';

/**
 * Base class for a custom row decoder, which turns each row's raw data
 * into the shape you want.
 *
 * Extend it when neither arrays nor plain objects suit you, for example
 * to build class instances or decode columns lazily. Pass an instance as
 * the `rowDecoder` option. For the built-in shapes, pass `'array'` or
 * `'object'` instead.
 *
 * Things to know:
 *
 * - Implement `decode()`. `decodeAt()` is an optional faster form.
 * - The `data` buffer passed to `decode()` is never reused, so a decoder
 *   may keep it to decode columns later.
 * - Keeping it holds up to 64KB of the socket's read buffer in memory.
 * - Results from a custom decoder report `rowType` as `'custom'`, unless
 *   the subclass overrides `rowType`.
 *
 * @example
 * ```ts
 * const objects = new ObjectRowDecoder();
 *
 * class MapRowDecoder extends RowDecoder {
 *   decode(parsers, data, columnCount, options, fields) {
 *     const row = objects.decode(parsers, data, columnCount, options, fields);
 *     return new Map(Object.entries(row));
 *   }
 * }
 *
 * const result = await connection.query('select id, name from users', {
 *   rowDecoder: new MapRowDecoder(),
 * });
 * result.rows?.[0].get('name');
 * result.rowType; // 'custom'
 * ```
 */
/* data is a zero-copy view into the socket's read buffer, and
   columnCount/parsers are exactly what parseRow/parseObjectRow take.
   Holding even one row's data keeps the whole chunk, and every other
   row's bytes in it, alive until released. */
export abstract class RowDecoder {
  /**
   * The row shape `QueryResult.rowType` reports for rows from this decoder.
   * Override it when a subclass returns a different shape.
   */
  /* 'custom' is the honest answer for a decoder nothing else knows about.
     The two built-ins name their own shape, and a subclass of one that
     keeps that shape inherits it. A decoder that returns a lazy view rather
     than a plain array is not 'array': a caller that indexes it because
     the result said so would read the wrong thing. */
  readonly rowType: 'array' | 'object' | 'custom' = 'custom';

  /**
   * Decodes one row. Every subclass implements this.
   *
   * @param parsers - One decode function per column, in column order.
   * @param data - The row's values, as a zero-copy view of their own (see
   *   the class doc for how long it may be kept).
   * @param columnCount - The number of columns in the row.
   * @param options - The query's data-mapping options (`utcDates`,
   *   `fetchAsString` and the rest).
   * @param fields - The column metadata, in column order.
   * @returns The row, in whatever shape this decoder produces.
   */
  abstract decode(
    parsers: AnyParseFunction[],
    data: Buffer,
    columnCount: number,
    options: DataMappingOptions,
    fields: FieldInfo[],
  ): any;

  /**
   * Optional faster form of `decode()` that reads the row in place: the
   * values are the `len` bytes at `offset` in `buffer`. Implement it when
   * the decoder does not keep the row's bytes.
   *
   * @param parsers - One decode function per column, in column order.
   * @param buffer - The socket's read buffer, shared with other rows.
   * @param offset - Where the row's values start in `buffer`.
   * @param len - How many bytes the row's values take.
   * @param columnCount - The number of columns in the row.
   * @param options - The query's data-mapping options.
   * @param fields - The column metadata, in column order.
   * @returns The row, in whatever shape this decoder produces.
   */
  /* Implementing it means no Buffer view is built for the row at all; a
     decoder that only implements decode() still gets one, as before. */
  decodeAt?(
    parsers: AnyParseFunction[],
    buffer: Buffer,
    offset: number,
    len: number,
    columnCount: number,
    options: DataMappingOptions,
    fields: FieldInfo[],
  ): any;
}

/**
 * Returns a row's bytes as a `Buffer` of their own.
 *
 * The driver uses it for rows it sets aside and reads later, and for a
 * decoder that only implements `decode()`.
 *
 * @param msg - The row as it arrived.
 * @returns A view of just its values.
 *
 * @internal
 */
export function dataRowBytes(msg: {
  buffer: Buffer;
  offset: number;
  len: number;
}): Buffer {
  return msg.buffer.subarray(msg.offset, msg.offset + msg.len);
}

/**
 * Reads each row into an array of values, in column order.
 *
 * This is the default. It is used when neither `rowDecoder` nor
 * `objectRows` is set, and by `rowDecoder: 'array'`.
 *
 * @example
 * ```ts
 * const result = await connection.query('select 1, 2', {
 *   rowDecoder: 'array',
 * });
 * result.rows?.[0]; // [1, 2]
 * ```
 */
export class ArrayRowDecoder extends RowDecoder {
  override readonly rowType: RowDecoder['rowType'] = 'array';

  decode(
    parsers: AnyParseFunction[],
    data: Buffer,
    columnCount: number,
    options: DataMappingOptions,
  ): any[] {
    return parseRow(parsers, data, columnCount, options);
  }

  override decodeAt(
    parsers: AnyParseFunction[],
    buffer: Buffer,
    offset: number,
    _len: number,
    columnCount: number,
    options: DataMappingOptions,
  ): any[] {
    return parseRow(parsers, buffer, columnCount, options, offset);
  }
}

/**
 * Reads each row into an object keyed by column name.
 *
 * Used by `rowDecoder: 'object'` and by the deprecated `objectRows: true`.
 *
 * @example
 * ```ts
 * const result = await connection.query('select 1 as a, 2 as b', {
 *   rowDecoder: 'object',
 * });
 * result.rows?.[0]; // { a: 1, b: 2 }
 * ```
 */
export class ObjectRowDecoder extends RowDecoder {
  override readonly rowType: RowDecoder['rowType'] = 'object';

  decode(
    parsers: AnyParseFunction[],
    data: Buffer,
    columnCount: number,
    options: DataMappingOptions,
    fields: FieldInfo[],
  ): object {
    return parseObjectRow(parsers, data, columnCount, options, fields);
  }

  override decodeAt(
    parsers: AnyParseFunction[],
    buffer: Buffer,
    offset: number,
    _len: number,
    columnCount: number,
    options: DataMappingOptions,
    fields: FieldInfo[],
  ): object {
    return parseObjectRow(
      parsers,
      buffer,
      columnCount,
      options,
      fields,
      offset,
    );
  }
}

/** The array decoder every query shares - it holds no state. */
export const DEFAULT_ARRAY_ROW_DECODER = new ArrayRowDecoder();
/** The object decoder every query shares - it holds no state. */
export const DEFAULT_OBJECT_ROW_DECODER = new ObjectRowDecoder();

interface RowDecoderOptions {
  rowDecoder?: 'array' | 'object' | RowDecoder;
  objectRows?: boolean;
}

/**
 * Returns the `RowDecoder` that the `rowDecoder` and `objectRows` options
 * select.
 *
 * An explicit `rowDecoder` wins over the deprecated `objectRows`. With
 * neither set, it returns the shared array decoder.
 *
 * @example
 * ```ts
 * resolveRowDecoder({ rowDecoder: 'object' }) === DEFAULT_OBJECT_ROW_DECODER; // true
 * ```
 *
 * @param options - The query options that carry the two settings.
 * @returns The decoder to use.
 *
 * @internal
 */
/* The single place this union gets resolved, so every call site
   (queryOnce/executeReused/the simple-query path/Cursor) applies the same
   precedence. */
export function resolveRowDecoder(options: RowDecoderOptions): RowDecoder {
  const { rowDecoder } = options;
  if (rowDecoder instanceof RowDecoder) return rowDecoder;
  if (rowDecoder === 'object') return DEFAULT_OBJECT_ROW_DECODER;
  if (rowDecoder === 'array') return DEFAULT_ARRAY_ROW_DECODER;
  return options.objectRows
    ? DEFAULT_OBJECT_ROW_DECODER
    : DEFAULT_ARRAY_ROW_DECODER;
}

/**
 * Returns the `rowType` that `QueryResult` and `Cursor` report for the
 * given options: the selected decoder's own `rowType`.
 *
 * @param options - The query options that carry `rowDecoder` and
 *   `objectRows`.
 * @returns `'array'`, `'object'` or `'custom'`.
 *
 * @internal
 */
/* Asked of the decoder rather than worked out from its class: an
   `instanceof` test answers 'array' for anything derived from
   ArrayRowDecoder, including a subclass that overrode decode() to return
   something else entirely - which is the only reason to subclass it. The
   built-ins declare their own shape, so the answers are unchanged, and a
   subclass that changes the shape can now say so. */
export function resolveRowType(
  options: RowDecoderOptions,
): 'array' | 'object' | 'custom' {
  return resolveRowDecoder(options).rowType;
}
