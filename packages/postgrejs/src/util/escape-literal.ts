// Ported from PostgreSQL 9.2.4 source code in src/interfaces/libpq/fe-exec.c
/**
 * Quotes a string as an SQL literal.
 *
 * Use it only when a value has to go into the statement text itself. A
 * parameter never needs it, so prefer `query()` with parameters, or the
 * `sql` tag, where you can.
 *
 * Things to know:
 *
 * - The string is wrapped in single quotes, and each embedded single
 *   quote and backslash is doubled.
 * - A string that contains a backslash gets an `E` prefix, preceded by a
 *   space (` E'...'`). The doubled backslashes are then read as escapes
 *   whatever `standard_conforming_strings` is set to.
 *
 * @example
 * ```ts
 * escapeLiteral("O'Brien"); // 'O''Brien'
 * escapeLiteral('a\\b'); //  E'a\\b'
 * ```
 *
 * @param str - The value to quote.
 * @returns The quoted literal.
 * @throws Error When the string holds a NUL byte, which PostgreSQL text
 *   cannot.
 */
/* Ported from PostgreSQL's own src/interfaces/libpq/fe-exec.c (9.2.4),
   so it quotes what libpq quotes, the way libpq quotes it. */
export function escapeLiteral(str: string): string {
  if (str.indexOf('\0') >= 0) {
    throw new Error('PostgreSQL text values cannot contain NUL (\\0) bytes');
  }

  let backSlash = false;
  let out = "'";
  let i;
  let c;
  const l = str.length;

  for (i = 0; i < l; i++) {
    c = str[i];
    if (c === "'") out += c + c;
    else if (c === '\\') {
      out += c + c;
      backSlash = true;
    } else out += c;
  }
  out += "'";

  if (backSlash) out = ' E' + out;

  return out;
}
