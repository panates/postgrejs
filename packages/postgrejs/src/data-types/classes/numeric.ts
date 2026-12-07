/**
 * An exact decimal from a `numeric` column, for values a JavaScript
 * number cannot hold.
 *
 * A `numeric` value decodes to a plain `number` when a double prints back
 * exactly the same digits, and to a `Numeric` otherwise. This is the same
 * rule `int8` follows with `number` and `bigint`. To get every `numeric`
 * as a string instead, set the `decimalAsString` option.
 *
 * Things to know:
 *
 * - `value` holds the digits exactly as the server wrote them.
 * - Pass a `Numeric` as a parameter and it goes out as `numeric`,
 *   unchanged.
 * - There is no `valueOf()`. `String(n)` and template literals give the
 *   exact text, `n + 1` concatenates, and `toNumber()` is the explicit,
 *   lossy way to get a double.
 *
 * @example
 * ```ts
 * const { rows } = await connection.query(
 *   "select 19.99::numeric as a, '12345678901234567.89'::numeric as b",
 *   { objectRows: true },
 * );
 * rows?.[0].a; // 19.99 (a number)
 * String(rows?.[0].b); // '12345678901234567.89' (a Numeric)
 * rows?.[0].b.toNumber(); // 12345678901234568
 * ```
 *
 * @example
 * ```ts
 * await connection.query('insert into ledger(amount) values ($1)', {
 *   params: [new Numeric('123456789012345678901234567890.123456')],
 * });
 * ```
 */
/* `numeric` exists to hold numbers a double cannot: more than about
   fifteen significant digits, or a magnitude past what prints in plain
   notation. Decoding one into a double throws away the reason the column
   was declared that way.

   It is a class rather than a bare string so that the value keeps saying
   what it is. A bare string parameter does reach a numeric column: it
   goes out with no declared type and the server resolves it there (see
   `util/unspecified-param.ts`). But that works only where there is a
   column to resolve it from: `determine()` answers `varchar` for it, an
   inlined literal is written with no cast, and a decoded one is
   indistinguishable from text. A `Numeric` carries the type with the
   digits.

   There is deliberately no `valueOf()`: arithmetic on one of these has to
   be an explicit decision. */
export class Numeric {
  /** The decimal as text, exactly as PostgreSQL wrote it or as it was given. */
  readonly value: string;

  /**
   * Wraps a decimal so it is sent as `numeric` without losing digits.
   *
   * @example
   * ```ts
   * const n = new Numeric('0.1000000000000000055511151231257827');
   * `${n}`; // '0.1000000000000000055511151231257827'
   * ```
   *
   * @param value - The decimal. A string is stored as it is, with no
   *   parsing or validation; a number or bigint is converted with
   *   `String()`.
   */
  constructor(value: string | number | bigint) {
    this.value = typeof value === 'string' ? value : String(value);
  }

  /** Returns the decimal exactly as PostgreSQL wrote it. It casts back through `::numeric`. */
  toString(): string {
    return this.value;
  }

  /**
   * Returns the same text as `toString()`, so `JSON.stringify()` writes
   * the decimal as a JSON string (`"123.45"`), not as an object with a
   * `value` field.
   */
  toJSON(): string {
    return this.value;
  }

  /**
   * Returns the same text as `toString()`.
   *
   * Encoders that follow `pg`'s convention call this to turn the value
   * into a literal, so a `Numeric` this client decoded can be handed
   * straight to one.
   */
  toPostgres(): string {
    return this.toString();
  }

  /**
   * Returns the value as a JavaScript number.
   *
   * This can lose digits, which is what this class otherwise prevents.
   * Call it only where a rounded double is what you want.
   *
   * @example
   * ```ts
   * new Numeric('12345678901234567.89').toNumber(); // 12345678901234568
   * ```
   */
  toNumber(): number {
    return parseFloat(this.value);
  }

  /**
   * Returns the text for every hint, the numeric one included.
   *
   * So `n + 1` concatenates, and `n * 2` goes through the string instead
   * of quietly rounding.
   */
  /* Coercing to a double behind the caller's back is the loss this class
     exists to prevent. */
  [Symbol.toPrimitive](): string {
    return this.value;
  }
}
