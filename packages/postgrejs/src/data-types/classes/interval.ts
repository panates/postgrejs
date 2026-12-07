/** The fields an Interval is built from; it keeps the ones that have a value. */
export interface IntervalFields {
  /** Years. */
  years?: number;
  /** Months. */
  months?: number;
  /** Days. */
  days?: number;
  /** Hours. */
  hours?: number;
  /** Minutes. */
  minutes?: number;
  /** Whole seconds; the sub-second part is in `milliseconds`. */
  seconds?: number;
  /**
   * The sub-second part in milliseconds, fractional down to a
   * microsecond: `interval '0.000001 seconds'` is `milliseconds: 0.001`.
   */
  milliseconds?: number;
}

const US_PER_SECOND = 1000000n;
const US_PER_MINUTE = 60n * US_PER_SECOND;
const US_PER_HOUR = 60n * US_PER_MINUTE;

function pad2(v: number): string {
  return v < 10 ? '0' + v : '' + v;
}

/**
 * A PostgreSQL `interval`: a number of months, a number of days and a
 * time, kept apart.
 *
 * Columns of type `interval` decode to an `Interval`, and an `Interval`
 * passed as a parameter goes out as one. To get `Temporal.Duration`
 * values instead, set the `temporalTypes` option.
 *
 * Things to know:
 *
 * - Only the fields that have a value are set. The others are
 *   `undefined`, so write `(iv.hours ?? 0) + 1`.
 * - Months, days and time are not converted into each other: only the
 *   server, with a calendar and a time zone, can add a month to a date.
 * - `milliseconds` holds the sub-second part and can be fractional:
 *   `interval '0.000001 seconds'` is `milliseconds: 0.001`.
 * - A negative interval puts the sign on each field that has a value:
 *   `interval '-1 day -2 hours'` is `{ days: -1, hours: -2 }`.
 * - The field names and shape match `pg` (`postgres-interval`), so code
 *   ported from it reads the same values.
 * - `totalMonths`, `totalMicroseconds`, `toString()` and `toISOString()`
 *   read an absent field as zero.
 *
 * @example
 * ```ts
 * const iv = new Interval({ days: 1, hours: 2 });
 * Object.keys(iv); // ['days', 'hours']
 * iv.minutes; // undefined
 * String(iv); // '1 day 02:00:00'
 * iv.toISOString(); // 'P0Y0M1DT2H0M0S'
 * ```
 *
 * @example
 * ```ts
 * const { rows } = await connection.query(
 *   "select interval '1 year 2 mons 3 days' as iv",
 *   { objectRows: true },
 * );
 * String(rows?.[0].iv); // '1 year 2 mons 3 days'
 * ```
 */
/* Months, days and time are three quantities because they are not
   convertible: a month is 28 to 31 days and a day is 23 to 25 hours
   across a DST boundary. Anything here that answered "how many
   milliseconds is this" would have to invent those lengths. The wire
   format carries the same three, and a zero among them is not a field.

   Unlike `pg`'s object, this one has a `toString()` (`pg`'s gives
   `[object Object]` in a log line) and a `toPostgres()`, so the value can
   be sent back. The fractional `milliseconds` is also `pg`'s behaviour,
   kept for the same reason as the field names.

   The fields are optional so that `iv.hours + 1` does not compile without
   saying what an absent one means. Which fields a value has depends on
   the value, not on the type, and the older shape (every field present
   and 0) hid that behind numbers nobody wrote. */
export class Interval implements IntervalFields {
  // `declare`, so that the class body emits nothing: a declared field is
  // defined as `undefined` on every instance under ES2022 class fields,
  // which is an own key again - exactly what this is getting rid of.
  /** Years, or undefined when there are none. */
  declare years?: number;
  /** Months, or undefined when there are none. */
  declare months?: number;
  /** Days, or undefined when there are none. */
  declare days?: number;
  /** Hours, or undefined when there are none. */
  declare hours?: number;
  /** Minutes, or undefined when there are none. */
  declare minutes?: number;
  /** Whole seconds; the sub-second part is in `milliseconds`. */
  declare seconds?: number;
  /** The sub-second part in milliseconds, fractional down to a microsecond. */
  declare milliseconds?: number;

  /**
   * Creates an interval from the fields you give.
   *
   * A field that is absent or zero is left undefined, not set to 0.
   *
   * @example
   * ```ts
   * const iv = new Interval({ hours: 1, minutes: 0, seconds: 30 });
   * Object.keys(iv); // ['hours', 'seconds']
   * String(iv); // '01:00:30'
   * ```
   *
   * @param fields - The fields to set. Every one is optional; omit the
   *   argument for a zero interval.
   */
  /* Why a zero is dropped: it is what every field of every interval
     would otherwise be filled with, and `{ days: 1 }` says what
     `interval '1 day'` is far better than the same thing plus six zeroes
     nobody wrote. */
  constructor(fields?: IntervalFields) {
    if (!fields) return;
    if (fields.years) this.years = fields.years;
    if (fields.months) this.months = fields.months;
    if (fields.days) this.days = fields.days;
    if (fields.hours) this.hours = fields.hours;
    if (fields.minutes) this.minutes = fields.minutes;
    if (fields.seconds) this.seconds = fields.seconds;
    if (fields.milliseconds) this.milliseconds = fields.milliseconds;
  }

  /**
   * Creates an interval from a microsecond count, a day count and a month
   * count, the three quantities the wire format carries.
   *
   * @example
   * ```ts
   * const iv = Interval.fromParts(9000000000n, 0, 13);
   * String(iv); // '1 year 1 mon 02:30:00'
   * ```
   *
   * @param microseconds - The time part, as a signed count of microseconds.
   *   It is split into hours, minutes, seconds and milliseconds.
   * @param days - The day count.
   * @param months - The month count. It is split into years and months, so
   *   13 gives `{ years: 1, months: 1 }`.
   * @returns The interval, keeping only the fields that come out non-zero.
   */
  static fromParts(
    microseconds: bigint,
    days: number,
    months: number,
  ): Interval {
    const negative = microseconds < 0n;
    let left = negative ? -microseconds : microseconds;
    const hours = left / US_PER_HOUR;
    left -= hours * US_PER_HOUR;
    const minutes = left / US_PER_MINUTE;
    left -= minutes * US_PER_MINUTE;
    const seconds = left / US_PER_SECOND;
    left -= seconds * US_PER_SECOND;
    const sign = negative ? -1 : 1;
    return new Interval({
      // Months are stored as one count and printed as years plus months,
      // so 13 comes back as a year and a month - which is what the server
      // does with `interval '13 mons'`.
      years: Math.trunc(months / 12),
      months: months % 12,
      days,
      hours: sign * Number(hours),
      minutes: sign * Number(minutes),
      seconds: sign * Number(seconds),
      milliseconds: (sign * Number(left)) / 1000,
    });
  }

  /** The whole month count, as the wire format carries it. */
  get totalMonths(): number {
    return (this.years ?? 0) * 12 + (this.months ?? 0);
  }

  /** The time part as a signed microsecond count, as the wire format carries it. */
  get totalMicroseconds(): bigint {
    // Split so that a fractional hours/minutes/seconds is folded in rather
    // than silently truncated, while whole values stay exact past what a
    // double can hold.
    const h = this.hours ?? 0;
    const mi = this.minutes ?? 0;
    const sec = this.seconds ?? 0;
    const whole = Math.trunc(h) * 3600 + Math.trunc(mi) * 60 + Math.trunc(sec);
    const fraction =
      (h - Math.trunc(h)) * 3600 +
      (mi - Math.trunc(mi)) * 60 +
      (sec - Math.trunc(sec));
    return (
      BigInt(whole) * US_PER_SECOND +
      BigInt(Math.round(fraction * 1e6 + (this.milliseconds ?? 0) * 1000))
    );
  }

  /**
   * Returns the interval as PostgreSQL prints it under the default
   * `IntervalStyle`, such as `1 day 02:00:00`.
   *
   * The text casts back through `::interval` and reads the way the same
   * value does in psql. A zero interval prints `00:00:00`.
   */
  toString(): string {
    const out: string[] = [];
    const { years, months, days } = this;
    // Singular only for exactly 1 - the server prints `-1 days`, not
    // `-1 day`.
    if (years) out.push(years + (years === 1 ? ' year' : ' years'));
    if (months) out.push(months + (months === 1 ? ' mon' : ' mons'));
    if (days) out.push(days + (days === 1 ? ' day' : ' days'));
    const us = this.totalMicroseconds;
    // The time is printed when it has a value, and also when nothing else
    // does - a zero interval is `00:00:00` rather than an empty string.
    if (us || !out.length) {
      const negative = us < 0n;
      let left = negative ? -us : us;
      const hours = left / US_PER_HOUR;
      left -= hours * US_PER_HOUR;
      const minutes = left / US_PER_MINUTE;
      left -= minutes * US_PER_MINUTE;
      const seconds = left / US_PER_SECOND;
      left -= seconds * US_PER_SECOND;
      let time =
        (negative ? '-' : '') +
        // Hours are not bounded at 24 and are padded only up to two
        // digits: `100000:00:00` is what the server prints.
        pad2(Number(hours)) +
        ':' +
        pad2(Number(minutes)) +
        ':' +
        pad2(Number(seconds));
      if (left) {
        time += '.' + String(left).padStart(6, '0').replace(/0+$/, '');
      }
      out.push(time);
    }
    return out.join(' ');
  }

  /**
   * Returns the interval as an ISO 8601 duration.
   *
   * Things to know:
   *
   * - Every component is printed, zero or not.
   * - The time components are normalized from `totalMicroseconds`, so 90
   *   minutes print as 1 hour 30 minutes.
   * - A negative time signs only the time components that have a value.
   *
   * @example
   * ```ts
   * new Interval({ days: 1, hours: 2 }).toISOString(); // 'P0Y0M1DT2H0M0S'
   * new Interval({ minutes: 90 }).toISOString(); // 'P0Y0M0DT1H30M0S'
   * new Interval({ days: -1, hours: -2 }).toISOString(); // 'P0Y0M-1DT-2H0M0S'
   * ```
   */
  toISOString(): string {
    const us = this.totalMicroseconds;
    const negative = us < 0n;
    let left = negative ? -us : us;
    const hours = left / US_PER_HOUR;
    left -= hours * US_PER_HOUR;
    const minutes = left / US_PER_MINUTE;
    left -= minutes * US_PER_MINUTE;
    const seconds = left / US_PER_SECOND;
    left -= seconds * US_PER_SECOND;
    // The sign goes on the components that have a value, not on all of
    // them: `interval '-1 day -2 hours'` is `P0Y0M-1DT-2H0M0S`, and
    // signing the empty ones printed `-0M-0S` - which is what `pg` does
    // not write and no reader expects.
    const sign = negative ? '-' : '';
    const signed = (v: bigint) => (v ? sign : '') + v;
    let secondsPart = (seconds || left ? sign : '') + seconds;
    if (left)
      secondsPart += '.' + String(left).padStart(6, '0').replace(/0+$/, '');
    return (
      'P' +
      (this.years ?? 0) +
      'Y' +
      (this.months ?? 0) +
      'M' +
      (this.days ?? 0) +
      'DT' +
      signed(hours) +
      'H' +
      signed(minutes) +
      'M' +
      secondsPart +
      'S'
    );
  }

  /**
   * Returns the same text as `toString()`.
   *
   * Encoders that follow `pg`'s convention call this to turn the value
   * into a literal, so an `Interval` this client decoded can be handed
   * straight to one.
   */
  /* This client's own parameter path never needed it, since it knows the
     class. */
  toPostgres(): string {
    return this.toString();
  }
}
