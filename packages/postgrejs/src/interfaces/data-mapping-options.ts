import type { OID } from '../types.js';
import type { PgDateStyle } from '../util/date-style.js';

/** How a server renders `money` - see `DataMappingOptions.moneyFormat`. */
export interface MoneyFormat {
  /** Fraction digits: 2 for `$1.00`, 0 for `¥1`, 3 for a dinar. */
  scale: number;
  /** The decimal separator the server prints, `.` or `,`. */
  decimalSeparator: string;
}

/**
 * One entry of `fetchAsString`: an OID on its own, or an OID with what
 * it should reach.
 */
export type FetchAsStringItem = OID | FetchAsStringSelector;

/** An OID named by `fetchAsString`, with what it reaches. */
export interface FetchAsStringSelector {
  oid: OID;

  /**
   * Whether naming a scalar type also selects columns of arrays of it.
   * Set `false` to get only the scalar as text.
   *
   * @defaultValue true
   */
  /* `false` reproduces pg, which hands back a scalar numeric as a string
     and a numeric[] as numbers. */
  arrays?: boolean;

  /**
   * Reserved: only `false` is accepted. Select a range column by naming
   * the range type itself, such as `numrange`.
   */
  ranges?: boolean;
}

/**
 * How values are turned into JavaScript and back.
 *
 * Set on the connection to apply to everything it runs, or per call to
 * apply to one - a call that says nothing takes the connection's.
 */
export interface DataMappingOptions {
  /**
   * Decode `numeric` and `money` as exact decimal strings instead of
   * numbers, so nothing is rounded. `true` selects both; an array selects
   * only the OIDs it names. Arrays and ranges of them follow.
   *
   * The string holds only the digits, an optional `-` and, for money, the
   * decimal point: no currency symbol or separators. `numeric`'s
   * non-finite values come back as `'NaN'`, `'Infinity'` and `'-Infinity'`.
   *
   * @defaultValue false
   */
  /* fetchAsString: [money] is different: it asks the server for its own
     rendering, `-$1,234.50`, written by lc_monetary. There is no
     conversion behind this option: both types build the exact decimal
     while decoding and then decide whether a double can carry it (a
     Numeric when it cannot); this hands back that same string, which a
     caller doing it themselves cannot get right for money without knowing
     the scale. */
  decimalAsString?: boolean | OID[];

  /**
   * Decode dates, times and intervals as `Temporal` values instead of
   * `Date` and `Interval`. `true` selects all five types; an array selects
   * only the OIDs it names (see `TemporalCapableOIDs`). Parameters are not
   * affected.
   *
   * Needs a `Temporal` polyfill such as `temporal-polyfill`, imported
   * before connecting. Added in 3.10.0.
   *
   * @defaultValue false
   */
  /* date -> PlainDate, time -> PlainTime, timestamp -> PlainDateTime,
     timestamptz -> ZonedDateTime, interval -> Duration. Each selected type
     brings its array and range types, because those carry a copy of the
     element's decoders rather than following it. What it buys: the
     microseconds a Date cannot hold, a timestamp with no guessed zone, and
     a date that stays a date. Building these values costs more than
     new Date. */
  temporalTypes?: boolean | OID[];

  /**
   * The time zone a `timestamptz` decoded as `Temporal.ZonedDateTime` is
   * shown in. The connection fills it in from the server's `TimeZone`;
   * set it only to show another zone. The instant is the same either way.
   */
  timeZone?: string;

  /**
   * How the server writes dates in text format, when not in ISO. The
   * connection fills it in from the server's `DateStyle`, so callers
   * rarely set it.
   */
  dateStyle?: PgDateStyle;

  /**
   * The scale and decimal separator of `money`. The connection asks the
   * server once, the first time it decodes a money column; set it to skip
   * that query or to read values from another server.
   */
  /* money's wire format is an int64 of the smallest currency unit, and how
     many of those make one is lc_monetary, which the server does not
     report. */
  moneyFormat?: MoneyFormat;

  /**
   * Whether date and time values are decoded as UTC rather than with the
   * process's local time offset.
   *
   * @defaultValue false
   */
  utcDates?: boolean;

  /**
   * OIDs whose columns come back as the string the server writes, not as
   * JavaScript values. Any OID works, even one with no decoder.
   *
   * For an array column, its own OID (`_timestamptz`) returns the whole
   * literal as one string; the element OID (`timestamptz`) returns an
   * array of strings.
   */
  /* This is a wire-level request: the listed columns are asked for in text
     format and returned unparsed. Bind's result format codes are
     positional, so the OIDs can only be mapped once the column types are
     known; a query whose statement is not prepared asks for the whole row
     as text instead (see IntlConnection.queryOnce()). */
  fetchAsString?: FetchAsStringItem[];

  /**
   * Return columns of types this client cannot decode (enums, composites,
   * extension types) as the server's text, instead of raw `Buffer`s.
   *
   * It costs one extra round trip the first time each statement runs on a
   * connection, because the statement must be prepared first.
   *
   * @defaultValue false
   */
  /* Result columns are requested in binary, and only types in the type map
     have a decoder; 54 built-ins (interval, inet, the range family,
     tsvector, money...) would otherwise arrive as a Buffer. The text is
     what pg returns for the same column. The cost measured on loopback:
     447µs instead of 233µs. A run with prepare: false asks for the whole
     row as text. A registered type is untouched. An array whose own OID is
     unregistered comes back as the array literal, not a JS array, and
     fields[i].dataTypeName stays empty: neither is knowable without the
     catalog, and pg answers the same way. */
  unknownTypesAsString?: boolean;
}
