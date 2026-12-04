import { BindParam } from '../connection/bind-param.js';
import { DataTypeMap, GlobalTypeMap } from '../data-type-map.js';
import type { DataMappingOptions } from '../interfaces/data-mapping-options.js';
import { arrayLeaf } from './array-leaf.js';
import { escapeIdentifier } from './escape-identifier.js';
import { escapeLiteral } from './escape-literal.js';
import { formatDateParam } from './format-datetime.js';
import { stringifyArrayLiteral } from './stringify-arrayliteral.js';
import { isUnspecifiedParam } from './unspecified-param.js';

/**
 * A statement built by the `sql` tag: its text, with the values pulled out
 * as parameters.
 *
 * You rarely create one directly. `sql`, `sql.ident()`, `sql.values()` and
 * `sql.set()` return one, and you pass it to `query()`, `execute()` or
 * `pipeline()`. You can also put one inside another `sql` template as a
 * fragment.
 *
 * Things to know:
 *
 * - `query()` sends `sql` and `params` separately. A value can never be
 *   read as SQL.
 * - `execute()` has no parameters. It sends `stringify()`, the text with
 *   each value written in as a literal.
 * - Parameters are the safer of the two. Prefer `query()` when you can.
 *
 * @example
 * ```ts
 * const req = sql`select * from users where id = ${7}`;
 * req.sql; // 'select * from users where id = $1'
 * req.params; // [7]
 * await connection.query(req);
 * ```
 */
/* The same object serves both protocols, which is the point of building it
   rather than a string. query() lets the server receive the values out of
   band; the Simple Query protocol behind execute() carries no parameters
   at all. Parameters are safe by construction; literals are only as safe
   as the encoder, which is why stringify() refuses to guess instead of
   producing something that looks plausible. */
export class QueryRequest {
  /** The statement text, with `$1`, `$2`, ... where the values go. */
  readonly sql: string;
  /** The values pulled out of the template, in placeholder order. */
  readonly params: any[];

  /**
   * Wraps statement text and its values.
   *
   * The `sql` tag and its helpers are the usual way to get one. Use the
   * constructor when you already have text with `$n` placeholders.
   *
   * @example
   * ```ts
   * const req = new QueryRequest('select * from users where id = $1', [7]);
   * ```
   *
   * @param text - The statement text, with `$n` placeholders.
   * @param params - The value for each placeholder, `$1` first.
   */
  constructor(text: string, params: any[]) {
    this.sql = text;
    this.params = params;
  }

  /**
   * Returns the statement with its values written in as literals.
   *
   * `execute()` calls this for you, since the Simple Query protocol has no
   * parameters. Call it yourself to log or inspect the final SQL. To run
   * the statement, `query()` is safer: it sends the values as parameters.
   *
   * Things to know:
   *
   * - Most values get an explicit cast, such as `'5'::int4` or
   *   `'(1,2)'::point`.
   * - A `string`, a `Date`, an array of strings or `Date`s, and an array of
   *   numbers or `bigint`s are written with no cast. The server types them
   *   from where they land, as it does for a parameter.
   * - A `BindParam` with an OID is always cast to that type.
   * - `null` and `undefined` become `null`.
   * - A placeholder with no value is left as it is.
   *
   * @example
   * ```ts
   * sql`select ${'x'}, ${5}`.stringify(); // select 'x', '5'::int4
   * ```
   *
   * @param options - How values are encoded as text (the same
   *   `DataMappingOptions` a query takes), plus `typeMap`, the types to
   *   encode with. `typeMap` defaults to the global type map.
   * @returns The statement text with every `$n` replaced by its literal.
   * @throws TypeError When a value's data type has no text encoding. Use
   *   `query()` instead, which sends it as a parameter.
   */
  /* The cast is there because a parameter carries its OID in the Bind
     message, but a literal carries nothing. Without it the server would
     infer a type from context, and the same statement could mean
     different things through query() and execute(). The uncast values
     are exactly the ones that go out as parameters with no declared type
     (see unspecified-param.ts). */
  stringify(options?: DataMappingOptions & { typeMap?: DataTypeMap }): string {
    const typeMap = options?.typeMap || GlobalTypeMap;
    const params = this.params;
    if (!params.length) return this.sql;
    // $1..$n, longest first so $10 is not matched as $1 followed by "0".
    return this.sql.replace(/\$(\d+)/g, (match, n) => {
      const i = +n - 1;
      if (i < 0 || i >= params.length) return match;
      return encodeLiteral(params[i], typeMap, options);
    });
  }
}

/**
 * Builds a `QueryRequest` from a template literal. Every interpolated value
 * becomes a bind parameter.
 *
 * Use it whenever a statement contains values. The values are never
 * written into the text, so they cannot be read as SQL. For a table or
 * column name, which cannot be a parameter, use `sql.ident()`.
 *
 * A nested `QueryRequest` is spliced in as a fragment, with its parameters
 * renumbered. This lets you build a statement from pieces, as the second
 * example shows.
 *
 * @example
 * ```ts
 * await connection.query(sql`select * from t where id = any(${[1, 3]})`);
 * ```
 *
 * @example
 * ```ts
 * const filter = city ? sql`where city = ${city}` : sql``;
 * await connection.query(sql`select * from t ${filter} order by id`);
 * ```
 *
 * @param strings - The template's literal parts.
 * @param values - The interpolated values. Each becomes a parameter,
 *   except a `QueryRequest`, which is spliced in as a fragment.
 * @returns The statement and its parameters.
 */
export function sql(
  strings: TemplateStringsArray,
  ...values: any[]
): QueryRequest {
  const params: any[] = [];
  let text = '';
  const l = strings.length;
  let i: number;
  for (i = 0; i < l; i++) {
    text += strings[i];
    if (i >= values.length) continue;
    const v = values[i];
    if (v instanceof QueryRequest) {
      // Renumber the fragment's placeholders onto this statement's params.
      const offset = params.length;
      text += v.sql.replace(/\$(\d+)/g, (_m, n) => '$' + (+n + offset));
      params.push(...v.params);
      continue;
    }
    params.push(v);
    text += '$' + params.length;
  }
  return new QueryRequest(text, params);
}

/**
 * Quotes a table, column or schema name for use inside a `sql` template.
 *
 * Use it for a name that is only known at run time. A plain interpolation
 * does not work for names: `$1` is always a value, so `${col}` in a `sql`
 * template selects the string, not the column. `sql.ident()` writes the
 * name into the statement instead, quoted the way PostgreSQL's own
 * `quote_ident()` does.
 *
 * The quoted name is case-sensitive: `Users` and `users` are different
 * tables.
 *
 * @example
 * ```ts
 * await connection.query(
 *   sql`select ${sql.ident(col)} from ${sql.ident(table)}`,
 * );
 * ```
 *
 * @param name - The table, column or schema name.
 * @returns A fragment holding the quoted name and no parameters.
 * @throws Error When `name` contains a NUL byte.
 */
sql.ident = function ident(name: string): QueryRequest {
  return new QueryRequest(escapeIdentifier(name), []);
};

/**
 * Builds the column list and VALUES clause of an INSERT from an object, or
 * from an array of objects for a multi-row insert.
 *
 * Use it to insert rows you already have as objects. For an UPDATE, use
 * `sql.set()`. For many thousands of rows, `copyFromRows()` is faster.
 *
 * Things to know:
 *
 * - Every value is a parameter.
 * - Without `columns`, the columns are the keys of the first row.
 * - Pass `columns` whenever the object comes from outside, such as a
 *   request body. Otherwise the input decides which columns are written.
 *
 * @example
 * ```ts
 * await connection.query(sql`insert into users ${sql.values(user)}`);
 * // insert into users ("id","name") values ($1,$2)
 * ```
 *
 * @example
 * ```ts
 * await connection.query(
 *   sql`insert into users ${sql.values(body, ['name', 'email'])}`,
 * );
 * ```
 *
 * @param data - One row, or an array of rows.
 * @param columns - The columns to write, in order. Defaults to the keys of
 *   the first row.
 * @returns A fragment, `(cols) values (...),(...)`, with one parameter per
 *   cell.
 * @throws TypeError When there are no rows, or no columns.
 */
/* The values are always parameters, so leaving out `columns` is not an
   SQL injection either way. It is the column list that should be decided
   by the caller rather than by the input. */
sql.values = function values(
  data: Record<string, any> | Record<string, any>[],
  columns?: string[],
): QueryRequest {
  const rows = Array.isArray(data) ? data : [data];
  if (!rows.length) throw new TypeError('sql.values() needs at least one row');
  const cols = columns ?? Object.keys(rows[0]);
  if (!cols.length)
    throw new TypeError('sql.values() needs at least one column');
  const params: any[] = [];
  const tuples = rows.map(row => {
    const placeholders = cols.map(c => {
      params.push(row[c]);
      return '$' + params.length;
    });
    return `(${placeholders.join(',')})`;
  });
  const names = cols.map(escapeIdentifier).join(',');
  return new QueryRequest(`(${names}) values ${tuples.join(',')}`, params);
};

/**
 * Builds the assignment list of an UPDATE from an object.
 *
 * Use it to update the columns you have as an object. For an INSERT, use
 * `sql.values()`.
 *
 * Every value is a parameter. Without `columns`, the columns are the keys
 * of `data`. Pass `columns` whenever the object comes from outside, as for
 * `sql.values()`.
 *
 * @example
 * ```ts
 * await connection.query(
 *   sql`update users set ${sql.set({ city })} where id = ${id}`,
 * );
 * // update users set "city" = $1 where id = $2
 * ```
 *
 * @param data - The new values, by column name.
 * @param columns - The columns to write, in order. Defaults to the keys of
 *   `data`.
 * @returns A fragment, `"col" = $1, ...`, with one parameter per column.
 * @throws TypeError When there are no columns.
 */
sql.set = function set(
  data: Record<string, any>,
  columns?: string[],
): QueryRequest {
  const cols = columns ?? Object.keys(data);
  if (!cols.length) throw new TypeError('sql.set() needs at least one column');
  const params: any[] = [];
  const assignments = cols.map(c => {
    params.push(data[c]);
    return `${escapeIdentifier(c)} = $${params.length}`;
  });
  return new QueryRequest(assignments.join(', '), params);
};

function encodeLiteral(
  value: any,
  typeMap: DataTypeMap,
  options?: DataMappingOptions,
): string {
  let v = value;
  let oid: number | undefined;
  if (v instanceof BindParam) {
    oid = v.oid;
    v = v.value;
  }
  if (v == null) return 'null';
  // A Date and a string go in bare, exactly as they go out as
  // parameters with no declared type (see unspecified-param.ts): an
  // unadorned literal is `unknown` and takes the type of wherever it
  // lands. The cast this path adds everywhere else is what keeps
  // query() and execute() meaning the same thing, and for these two it
  // is what would break that - `'{"a":1}'::varchar` is refused by a
  // json column that takes the parameter without complaint.
  if (oid == null && isUnspecifiedParam(v)) {
    if (!Array.isArray(v))
      return escapeLiteral(
        v instanceof Date ? formatDateParam(v, options) : '' + v,
      );
    return escapeLiteral(
      stringifyArrayLiteral(
        v,
        options,
        arrayLeaf(v) instanceof Date ? formatDateParam : undefined,
      ),
    );
  }
  oid = oid ?? typeMap.determine(v);
  /* c8 ignore start - typeMap.determine() always falls back to the
     "unknown" oid rather than returning null/undefined, so this can't
     currently be reached through any public call path. */
  if (oid == null)
    throw new TypeError(
      `Cannot write ${describe(v)} into a statement as a literal: no data type matches it. ` +
        `Use query() instead, which sends it as a parameter.`,
    );
  /* c8 ignore stop */
  const dataType = typeMap.get(oid);
  if (!dataType?.encodeText)
    throw new TypeError(
      `Cannot write ${describe(v)} into a statement as a literal: ` +
        `data type "${dataType?.name ?? oid}" has no text encoding. ` +
        `Use query() instead, which sends it as a parameter.`,
    );
  const cast = dataType.name;
  if (dataType.elementsOID) {
    const elementType = typeMap.get(dataType.elementsOID);
    const arr = (Array.isArray(v) ? v : [v]).map(x =>
      x == null
        ? 'null'
        : escapeLiteral(elementType!.encodeText!(x, options || {})),
    );
    return `ARRAY[${arr.join(',')}]::${cast}`;
  }
  return `${escapeLiteral(dataType.encodeText(v, options || {}))}::${cast}`;
}

function describe(v: any): string {
  const t = typeof v;
  if (t === 'object') return v.constructor?.name || 'object';
  return t;
}
