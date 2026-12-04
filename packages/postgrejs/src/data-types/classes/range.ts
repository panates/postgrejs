import type { OID } from '../../types.js';
import { REQUIRES_TYPE_OID, setTypeOid } from './type-oid.js';

/** Which ends of a range include their bound, written as PostgreSQL writes it. */
export type RangeBounds = '[)' | '[]' | '()' | '(]';

function formatBound(v: unknown): string {
  if (v === null || v === undefined) return '';
  // A Date renders as an ISO 8601 timestamp rather than the JavaScript
  // form: PostgreSQL accepts it back, `Mon Oct 22 2020 ...` it does not,
  // and the point of this method is that the string casts to a range
  // again.
  const s = v instanceof Date ? v.toISOString() : String(v);
  // The server quotes a bound that is empty or carries anything that
  // would be read as punctuation of the literal itself - whitespace
  // included, which is why a timestamp is always quoted. Inside the
  // quotes a quote and a backslash are each doubled.
  if (s === '' || /["\\()[\],]|\s/.test(s))
    return '"' + s.replace(/\\/g, '\\\\').replace(/"/g, '""') + '"';
  return s;
}

/**
 * A value of one of PostgreSQL's range types, such as `int4range` or
 * `tstzrange`: a lower and an upper bound, each of which may be absent
 * or included.
 *
 * Columns of the six range types decode to a `Range`, and columns of
 * their multirange counterparts to a plain `Range[]`. Build one yourself
 * to send a range as a parameter.
 *
 * Things to know:
 *
 * - The bounds are the element type's own JavaScript values: numbers for
 *   an `int4range`, `Date`s for a `tstzrange`.
 * - An absent bound is `null`, and the range runs to infinity on that
 *   side. PostgreSQL's own constructors take it the same way:
 *   `int4range(null, 10)`.
 * - `empty` (no values at all) and `(,)` (unbounded at both ends) are
 *   opposites. Only `isEmpty` tells them apart.
 * - The server normalizes discrete types: `int4range(1,10,'[]')` comes
 *   back as `[1,11)`. So `upperInclusive` is false for every decoded
 *   `int4range`, `int8range` and `daterange`.
 * - A decoded `Range` remembers its type, so it can be sent back as a
 *   parameter as it is. One you build needs the `oid` constructor
 *   argument or a `BindParam`; without either, the query throws a
 *   `TypeError`.
 * - Over dates, `toString()` prints each bound in ISO 8601, which is not
 *   always what the server prints. A parameter goes out in the server's
 *   own form.
 *
 * @example
 * ```ts
 * const r = new Range(1, 10); // the default bounds, [1,10)
 * r.lowerInclusive; // true
 * r.upperInclusive; // false
 * String(r); // '[1,10)'
 *
 * String(new Range(null, 10)); // '(,10)', unbounded below
 * String(new Range(1, 10, '[]')); // '[1,10]'
 * String(Range.empty()); // 'empty'
 * ```
 *
 * @example
 * ```ts
 * const r = new Range(1, 10, '[)', DataTypeOIDs.int4range);
 * await connection.query('insert into bookings(seats) values ($1)', {
 *   params: [r],
 * });
 *
 * const { rows } = await connection.query(
 *   "select int4range(1, 10, '[]') as seats",
 *   { objectRows: true },
 * );
 * rows?.[0].seats.upper; // 11
 * ```
 */
/* `empty` is a value of its own rather than a range whose bounds happen
   to meet. The discrete normalization is PostgreSQL's, not this class
   losing a bound: for integers `[1,10]` and `[1,11)` are the same set.

   `toString()` cannot print a date range the way the server does: a
   `Range` holds `Date`s and cannot tell whether it came from a
   `daterange`, a `tsrange` or a `tstzrange`, which the server renders
   three different ways. The ISO 8601 instant is the truth about the
   `Date` and something PostgreSQL accepts back, but not byte-for-byte
   what a `daterange` prints. The exact wire form goes out when the Range
   is a parameter, where the element type's own renderer is in reach.

   The OID a decoded Range carries sits on a non-enumerable symbol, so it
   does not show up in `JSON.stringify()` or `Object.keys()`. */
export class Range<T = any> {
  /**
   * All six range types answer `instanceof Range`, so one has to be named
   * rather than guessed - see REQUIRES_TYPE_OID.
   */
  static readonly [REQUIRES_TYPE_OID] = true;

  /** The lower bound, or null when the range runs to negative infinity. */
  lower: T | null;
  /** The upper bound, or null when the range runs to infinity. */
  upper: T | null;
  /**
   * Whether the range includes its lower bound. Always false when
   * `lower` is null.
   */
  lowerInclusive: boolean;
  /**
   * Whether the range includes its upper bound. Always false when
   * `upper` is null, and false for every decoded `int4range`,
   * `int8range` and `daterange` (see the class doc).
   */
  upperInclusive: boolean;
  /** True for `empty`, which contains no values - not the same as `(,)`. */
  isEmpty: boolean;

  /**
   * Creates a range from two bounds.
   *
   * An absent bound is never inclusive, whatever `bounds` says: the
   * server prints `(` for it.
   *
   * @example
   * ```ts
   * const r = new Range(null, 10, '[]', DataTypeOIDs.int4range);
   * String(r); // '(,10]'
   * r.lowerInclusive; // false
   * ```
   *
   * @param lower - The lower bound, or null (the default) for a range
   *   unbounded below.
   * @param upper - The upper bound, or null (the default) for a range
   *   unbounded above.
   * @param bounds - Which ends include their bound. Defaults to `'[)'`.
   * @param oid - The range type, such as `DataTypeOIDs.int4range`. Needed
   *   to send a Range you build, unless you wrap it in
   *   `new BindParam(oid, range)`; without either, the query throws a
   *   `TypeError`.
   */
  constructor(
    lower: T | null = null,
    upper: T | null = null,
    bounds: RangeBounds = '[)',
    oid?: OID,
  ) {
    this.lower = lower;
    this.upper = upper;
    // An absent bound is never inclusive; the server prints `(` for it
    // whatever was asked for.
    this.lowerInclusive = bounds.charAt(0) === '[' && lower !== null;
    this.upperInclusive = bounds.charAt(1) === ']' && upper !== null;
    this.isEmpty = false;
    if (oid !== undefined) setTypeOid(this, oid);
  }

  /**
   * Creates the empty range, which contains no values.
   *
   * @example
   * ```ts
   * const none = Range.empty(DataTypeOIDs.int4range);
   * none.isEmpty; // true
   * String(none); // 'empty'
   * ```
   *
   * @param oid - Which range type this is, as for the constructor.
   * @returns A Range whose `isEmpty` is true.
   */
  static empty<T = any>(oid?: OID): Range<T> {
    const r = new Range<T>(null, null, '[)', oid);
    r.isEmpty = true;
    return r;
  }

  /**
   * Returns the range as PostgreSQL prints it, such as `[1,10)` or
   * `empty`.
   *
   * The text casts straight back through `::int4range` and reads the way
   * the same value does in psql. Date bounds print in ISO 8601, which
   * PostgreSQL accepts back but does not always print itself.
   */
  toString(): string {
    if (this.isEmpty) return 'empty';
    return (
      (this.lowerInclusive && this.lower !== null ? '[' : '(') +
      formatBound(this.lower) +
      ',' +
      formatBound(this.upper) +
      (this.upperInclusive && this.upper !== null ? ']' : ')')
    );
  }

  /**
   * Returns the same text as `toString()`.
   *
   * Encoders that follow `pg`'s convention call this to turn the value
   * into a literal, so a `Range` this client decoded can be handed
   * straight to one.
   */
  toPostgres(): string {
    return this.toString();
  }
}
