/**
 * The exact decimal a `numeric` column holds, for the values a
 * JavaScript number cannot carry.
 *
 * `numeric` exists precisely to hold numbers a double cannot - more than
 * about fifteen significant digits, or a magnitude past what prints in
 * plain notation - so decoding one into a double throws away the reason
 * the column was declared that way. A `numeric` value decodes to a plain
 * `number` when a double prints back exactly the same digits, and to a
 * `Numeric` otherwise - the same contract `int8` has with `number` and
 * `BigInt`. A `Numeric` carries the digits exactly as the server wrote
 * them, and goes back out as a `numeric` parameter unchanged.
 *
 * It is a class rather than a bare string so that the value keeps
 * saying what it is. A bare string parameter does reach a numeric
 * column - it goes out with no declared type and the server resolves it
 * there (see `util/unspecified-param.ts`) - but only where there is a
 * column to resolve it from: `determine()` answers `varchar` for it, an
 * inlined literal is written with no cast, and a decoded one is
 * indistinguishable from text. A `Numeric` carries the type with the
 * digits.
 *
 * There is deliberately no `valueOf()`. Arithmetic on one of these has
 * to be an explicit decision - `Symbol.toPrimitive` hands back the exact
 * text for every hint, so `String(n)` and `${n}` are lossless, and
 * `toNumber()` is the way to ask for the double and say so.
 */
export class Numeric {
  /** The decimal as text, exactly as PostgreSQL wrote it or as it was given. */
  readonly value: string;

  /**
   * @param value - The decimal. A string is stored as it is, with no
   *   parsing or validation; a number or bigint is converted with
   *   `String()`.
   */
  constructor(value: string | number | bigint) {
    this.value = typeof value === 'string' ? value : String(value);
  }

  /** The decimal exactly as PostgreSQL wrote it; casts back through `::numeric`. */
  toString(): string {
    return this.value;
  }

  /**
   * The same text as `toString()`, so `JSON.stringify()` writes the
   * decimal as a JSON string (`"123.45"`) rather than as an object with a
   * `value` field.
   */
  toJSON(): string {
    return this.value;
  }

  /**
   * The literal PostgreSQL reads back, for an encoder that asks the value
   * how to write itself - `pg`'s convention, and the reason a value this
   * client decoded can be handed straight to one.
   */
  toPostgres(): string {
    return this.toString();
  }

  /** The value as a double, which is lossy - that is the whole point of this class. */
  toNumber(): number {
    return parseFloat(this.value);
  }

  /**
   * The text for every hint, the numeric one included: coercing to a
   * double behind the caller's back is the loss this class exists to
   * prevent, so `n * 2` has to go through the string and `n + 1`
   * concatenates rather than quietly rounding.
   */
  [Symbol.toPrimitive](): string {
    return this.value;
  }
}
