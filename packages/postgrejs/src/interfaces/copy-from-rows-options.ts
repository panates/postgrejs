import type { DataTypeMap } from '../data-type-map.js';
import type { OID } from '../types.js';
import type { DataMappingOptions } from './data-mapping-options.js';

/**
 * What `copyFromRows()` takes: which columns the rows line up with, how
 * to encode their values, and how to stop.
 */
export interface CopyFromRowsOptions extends DataMappingOptions {
  /**
   * Type registry used to encode values.
   *
   * @defaultValue `GlobalTypeMap`
   */
  typeMap?: DataTypeMap;
  /**
   * Destination columns, in the order the rows supply them.
   *
   * @defaultValue every column of the table, in table order
   */
  columns?: string[];
  /**
   * Type OIDs of the columns, which saves the round trip that asks the
   * server for them. They must match the table exactly: binary COPY does
   * no conversion, and a wrong OID can store wrong values.
   */
  /* A wrong OID either gets the stream rejected or, for two types that
     happen to share a width, stores the bytes as the wrong value. */
  columnTypes?: OID[];
  /**
   * Bytes to accumulate before sending a CopyData message. Anything from
   * 64KB to 256KB measures much the same, while a message per row is
   * roughly ten times slower.
   *
   * @defaultValue 131072 (128KB)
   */
  chunkSize?: number;
  /**
   * What to do with a value its column's type cannot encode, such as
   * `'abc'` for an integer: `'throw'` aborts the copy, `'null'` writes
   * NULL, `'skip'` drops the row. The result counts the nulled and skipped
   * rows. NaN and Infinity are valid values, not invalid ones.
   *
   * @defaultValue `'throw'`
   */
  /* 'null' and 'skip' are for a load big enough that abandoning it over one
     bad record costs more than the record is worth; the counts keep a
     tolerant load from looking clean. PostgreSQL stores NaN and Infinity in
     float and numeric columns as values distinct from NULL. */
  onInvalidValue?: 'throw' | 'null' | 'skip';
}

/** What `copyFromRows()` reports back. */
export interface CopyFromRowsResult {
  /** Rows actually sent to the server. */
  rowCount: number;
  /**
   * Rows dropped under `onInvalidValue: 'skip'`. Always 0 otherwise, and a
   * non-zero value here is the only sign a tolerant load lost anything.
   */
  skippedRows: number;
  /** Values replaced with NULL under `onInvalidValue: 'null'`. */
  nulledValues: number;
}
