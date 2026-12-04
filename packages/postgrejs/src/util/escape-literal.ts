// Ported from PostgreSQL 9.2.4 source code in src/interfaces/libpq/fe-exec.c
/**
 * Quotes a string as an SQL literal: wraps it in single quotes and doubles
 * every embedded single quote and backslash. A string that contains a
 * backslash gets an `E` prefix, preceded by a space (` E'...'`), so the
 * doubled backslashes are read as escapes whatever
 * `standard_conforming_strings` is set to.
 *
 * For anything that has to put a value into the statement text; a
 * parameter never needs this.
 *
 * ```ts
 * escapeLiteral("O'Brien"); // 'O''Brien'
 * escapeLiteral('a\\b');   //  E'a\\b'
 * ```
 *
 * @param str - The value to quote.
 * @returns The quoted literal.
 * @throws Error When the string holds a NUL byte, which PostgreSQL text
 * cannot.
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
