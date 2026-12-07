// noinspection RegExpUnnecessaryNonCapturingGroup
import { parseStyledDateTime, type PgDateStyle } from './date-style.js';
import { fastParseInt } from './fast-parseint.js';
import { parsePgTimestampString } from './parse-pg-timestamp.js';

// noinspection RegExpUnnecessaryNonCapturingGroup
const TIMESTAMP_PATTERN =
  /^(\d{4})-?(0[1-9]|1[012])?-?([123]0|[012][1-9]|31)?(?:[T ]?([01][0-9]|2[0-3]):?([0-5][0-9]):?([0-5][0-9])?(?:\.(\d+))?(?:(Z)|(?:([+-])([01]?[0-9]|2[0-3]):?([0-5][0-9])?))?)?$/;
type DateArgs = [number, number, number, number, number, number, number];

function noMatch(str: string): Date | number {
  if (str === 'infinity' || str === 'Infinity') return Infinity;
  if (str === '-infinity' || str === '-Infinity') return -Infinity;
  return new Date('invalid');
}

function fillTimeArgs(m: RegExpMatchArray, args: DateArgs): void {
  for (let i = 3; i < 7; i++) {
    const s = m[i + 1];
    if (i === 6 && s) {
      args[i] = fastParseInt((s + '000').slice(0, 3));
    } else {
      args[i] = fastParseInt(s) || 0;
    }
  }
}

/**
 * Reads a `date` as the server wrote it in text, such as `2024-01-31`.
 *
 * The driver decodes `date` columns for you. Use this when you have the
 * text yourself, for example from a text-format COPY or a value cast to
 * text.
 *
 * Things to know:
 *
 * - `infinity` and `-infinity` become `Infinity` and `-Infinity`.
 * - Text it cannot read gives an invalid Date (`getTime()` is `NaN`). It
 *   does not throw.
 * - Pass `dateStyle` when the session's DateStyle is not ISO. It decides
 *   whether `01/02/2024` is January or February.
 *
 * @example
 * ```ts
 * parseDate('2024-01-31', true); // 2024-01-31T00:00:00.000Z
 * ```
 *
 * @param str - The value's text.
 * @param utc - Whether to build the Date at midnight UTC rather than local
 *   midnight. Defaults to false.
 * @param dateStyle - The session's DateStyle, when it is not ISO.
 * @returns The date, `Infinity`, `-Infinity`, or an invalid Date.
 */
export function parseDate(
  str: string,
  utc?: boolean,
  dateStyle?: PgDateStyle,
): Date | number {
  if (dateStyle) {
    const styled = parseStyledDateTime(str, dateStyle, utc);
    if (styled) return styled;
  }
  const m = str.match(TIMESTAMP_PATTERN);
  if (!m) return noMatch(str);

  const args: DateArgs = [1970, 0, 1, 0, 0, 0, 0];
  args[0] = fastParseInt(m[1]) || 0;
  args[1] = fastParseInt(m[2]) || 0;
  // Regression test: day defaults to 1 when omitted (a bare year or
  // year-month string, both valid per TIMESTAMP_PATTERN) - `|| 0` used to
  // leave it at 0, and Date.UTC()'s day is 1-indexed, so "day 0" silently
  // rolled back to the last day of the *previous* month.
  args[2] = fastParseInt(m[3]) || 1;
  // Months start from 0
  if (args[1] > 0) args[1]--;

  if (m[8] || utc) return new Date(Date.UTC(...args));
  return new Date(...args);
}

/**
 * Reads a `timestamp` (without time zone) as the server wrote it in text,
 * such as `2024-01-31 10:20:30.123`.
 *
 * Use it for text you have yourself, as for `parseDate()`. For a value
 * that carries an offset, use `parseDateTimeTz()`.
 *
 * Things to know:
 *
 * - `infinity` and `-infinity` become `Infinity` and `-Infinity`.
 * - Text it cannot read gives an invalid Date (`getTime()` is `NaN`). It
 *   does not throw.
 * - With `utc` false and no `dateStyle`, text in a form PostgreSQL does
 *   not write is also tried with `new Date(str)`.
 *
 * @example
 * ```ts
 * parseDateTime('2024-01-31 10:20:30.123', true);
 * // 2024-01-31T10:20:30.123Z
 * ```
 *
 * @param str - The value's text.
 * @param utc - Whether to take the wall-clock time as UTC rather than
 *   local time. Defaults to false.
 * @param dateStyle - The session's DateStyle, when it is not ISO.
 * @returns The timestamp, `Infinity`, `-Infinity`, or an invalid Date.
 */
export function parseDateTime(
  str: string,
  utc?: boolean,
  dateStyle?: PgDateStyle,
): Date | number {
  if (dateStyle) {
    const styled = parseStyledDateTime(str, dateStyle, utc);
    if (styled) return styled;
  }
  if (!utc) {
    if (str === 'infinity') return Infinity;
    if (str === '-infinity') return -Infinity;
    const fast = parsePgTimestampString(str);
    if (fast) return fast;
    // Only reached under the ISO DateStyle: `new Date()` reads
    // `05.03.2024` as the third of May, and a session that renders dates
    // that way has said so above.
    if (!dateStyle) {
      const d = new Date(str);
      if (!isNaN(d.getTime())) return d;
    }
  }

  const m = str.match(TIMESTAMP_PATTERN);
  if (!m) return noMatch(str);

  const args: DateArgs = [1970, 0, 1, 0, 0, 0, 0];
  args[0] = fastParseInt(m[1]) || 0;
  args[1] = fastParseInt(m[2]) || 0;
  // Regression test: day defaults to 1 when omitted (a bare year or
  // year-month string, both valid per TIMESTAMP_PATTERN) - `|| 0` used to
  // leave it at 0, and Date.UTC()'s day is 1-indexed, so "day 0" silently
  // rolled back to the last day of the *previous* month.
  args[2] = fastParseInt(m[3]) || 1;
  // Months start from 0
  if (args[1] > 0) args[1]--;
  fillTimeArgs(m, args);

  if (m[8] || utc) return new Date(Date.UTC(...args));
  return new Date(...args);
}

/**
 * Reads a `timestamptz` as the server wrote it in text, offset included,
 * such as `2024-01-31 10:20:30.123+03`.
 *
 * Use it for text you have yourself, as for `parseDate()`. For a value
 * with no offset, use `parseDateTime()`.
 *
 * Things to know:
 *
 * - An offset in the text is always applied, whatever `utc` says.
 * - `infinity` and `-infinity` become `Infinity` and `-Infinity`.
 * - Text it cannot read gives an invalid Date (`getTime()` is `NaN`). It
 *   does not throw.
 *
 * @example
 * ```ts
 * parseDateTimeTz('2024-01-31 10:20:30+03'); // 2024-01-31T07:20:30.000Z
 * ```
 *
 * @param str - The value's text.
 * @param utc - Whether to build the Date in UTC rather than locally, for
 *   a value that carries no offset. Defaults to false.
 * @param dateStyle - The session's DateStyle, when it is not ISO.
 * @returns The instant, `Infinity`, `-Infinity`, or an invalid Date.
 */
export function parseDateTimeTz(
  str: string,
  utc?: boolean,
  dateStyle?: PgDateStyle,
): Date | number {
  if (dateStyle) {
    const styled = parseStyledDateTime(str, dateStyle, utc);
    if (styled) return styled;
  }
  if (str === 'infinity') return Infinity;
  if (str === '-infinity') return -Infinity;
  const fast = parsePgTimestampString(str);
  if (fast) return fast;
  // See parseDateTime(): the engine's guess is only trusted where the
  // session renders ISO.
  if (!dateStyle) {
    const native = new Date(str);
    if (!isNaN(native.getTime())) return native;
  }

  const m = str.match(TIMESTAMP_PATTERN);
  if (!m) return noMatch(str);

  const args: DateArgs = [1970, 0, 1, 0, 0, 0, 0];
  args[0] = fastParseInt(m[1]) || 0;
  args[1] = fastParseInt(m[2]) || 0;
  // Regression test: day defaults to 1 when omitted (a bare year or
  // year-month string, both valid per TIMESTAMP_PATTERN) - `|| 0` used to
  // leave it at 0, and Date.UTC()'s day is 1-indexed, so "day 0" silently
  // rolled back to the last day of the *previous* month.
  args[2] = fastParseInt(m[3]) || 1;
  // Months start from 0
  if (args[1] > 0) args[1]--;
  fillTimeArgs(m, args);

  if (m[9]) {
    const r = m[9] === '-' ? -1 : 1;
    args[3] -= (fastParseInt(m[10]) || 0) * r;
    args[4] -= (fastParseInt(m[11]) || 0) * r;
    return new Date(Date.UTC(...args));
  }
  if (m[8] || utc) return new Date(Date.UTC(...args));
  return new Date(...args);
}
