/**
 * Quotes a table, column or schema name so it can be written into a
 * statement safely.
 *
 * Use it when you build SQL text by hand and a name is only known at run
 * time. Inside a `sql` template, use `sql.ident()`, which calls this. Values
 * never need it: send them as parameters.
 *
 * Things to know:
 *
 * - The name is wrapped in double quotes, and each embedded double quote
 *   is doubled. Whatever it contains stays one identifier.
 * - The result is always quoted, so it is case-sensitive:
 *   `escapeIdentifier('Users')` names the table `Users`, not `users`.
 *
 * @example
 * ```ts
 * escapeIdentifier('my"column'); // '"my""column"'
 * ```
 *
 * @param str - The table, column or schema name to quote.
 * @returns The name in double quotes, with embedded double quotes doubled.
 * @throws Error When `str` contains a NUL (`\0`) byte, which would cut the
 *   name short on the wire.
 */
/* Identifiers cannot be parameters - `$1` is always a value - so a
   dynamic name has to go into the SQL text itself, which is exactly where
   an injection would get in. Quoting is what closes that.

   Named after PostgreSQL's own `quote_ident()`. Ported from
   src/interfaces/libpq/fe-exec.c. */
export function escapeIdentifier(str: string): string {
  // A NUL byte would silently truncate the identifier at the protocol level
  // - same reason escapeLiteral() refuses it.
  if (str.indexOf('\0') >= 0) {
    throw new Error('PostgreSQL identifiers cannot contain NUL (\\0) bytes');
  }
  let out = '"';
  const l = str.length;
  let i: number;
  let c: string;
  for (i = 0; i < l; i++) {
    c = str[i];
    if (c === '"') out += c + c;
    else out += c;
  }
  return out + '"';
}
