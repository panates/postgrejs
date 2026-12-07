/**
 * Whether a value is a bare object literal rather than an instance of
 * some class.
 *
 * The geometric types accept both - a Point, and the `{x, y}` that was
 * the only thing they returned before these classes existed - but a
 * BoxType must not claim a LineSegment just because it carries the same
 * four numbers, so the shape check is limited to plain objects.
 */
function isPlainObject(v: any): boolean {
  return (
    v !== null &&
    typeof v === 'object' &&
    Object.getPrototypeOf(v) === Object.prototype
  );
}

function isNum(v: any): boolean {
  return typeof v === 'number';
}

/**
 * A PostgreSQL `point`: one position in the plane.
 *
 * Columns of type `point` decode to a `Point`. As a parameter, a plain
 * object with exactly the keys `x` and `y`, both numbers, works too.
 *
 * @example
 * ```ts
 * await connection.query('insert into stores(location) values ($1)', {
 *   params: [new Point(28.97, 41.01)],
 * });
 * String(new Point(1, 2)); // '(1,2)'
 * ```
 */
export class Point {
  /** The x coordinate. */
  x: number;
  /** The y coordinate. */
  y: number;

  /**
   * Creates a point.
   *
   * @param x - The x coordinate. Defaults to 0.
   * @param y - The y coordinate. Defaults to 0.
   */
  constructor(x: number = 0, y: number = 0) {
    this.x = x;
    this.y = y;
  }

  /** Returns the point as PostgreSQL prints it, such as `(1,2)`. It casts back through `::point`. */
  toString(): string {
    return `(${this.x},${this.y})`;
  }

  /**
   * Returns the same text as `toString()`.
   *
   * Encoders that follow `pg`'s convention call this to turn the value
   * into a literal, so a value this client decoded can be handed straight
   * to one.
   */
  toPostgres(): string {
    return this.toString();
  }

  /**
   * Tells whether a value is a plain object with exactly the numeric keys
   * `x` and `y`, which the `point` type accepts as a parameter.
   *
   * @param v - The value to check.
   * @returns True for a plain `{ x, y }` object, false otherwise,
   *   including for a `Point`.
   */
  /* c8 ignore next 3 */
  static isPointLike(v: any): boolean {
    return (
      isPlainObject(v) &&
      Object.keys(v).length === 2 &&
      isNum(v.x) &&
      isNum(v.y)
    );
  }
}

/**
 * A PostgreSQL `circle`: a centre and a radius.
 *
 * Columns of type `circle` decode to a `Circle`. As a parameter, a plain
 * object with exactly the keys `x`, `y` and `radius` (or `r`), all
 * numbers, works too.
 *
 * @example
 * ```ts
 * const c = new Circle(0, 0, 5);
 * String(c); // '<(0,0),5>'
 * await connection.query('insert into zones(area) values ($1)', {
 *   params: [c],
 * });
 * ```
 */
export class Circle {
  /** The x coordinate of the centre. */
  x: number;
  /** The y coordinate of the centre. */
  y: number;
  /**
   * The radius. This is the real property, the one `Object.keys()` and
   * `JSON.stringify()` report, and `pg`'s own spelling; `r` is a
   * deprecated accessor onto it.
   */
  radius: number;

  /**
   * Creates a circle.
   *
   * @param x - The x coordinate of the centre. Defaults to 0.
   * @param y - The y coordinate of the centre. Defaults to 0.
   * @param radius - The radius. Defaults to 0.
   */
  constructor(x: number = 0, y: number = 0, radius: number = 0) {
    this.x = x;
    this.y = y;
    this.radius = radius;
  }

  /**
   * The radius, under the name this client used up to 3.9. Reads and
   * writes `radius`.
   *
   * @deprecated use `radius`
   */
  /* `pg` spells it `radius`, and a value decoded here should be usable
     wherever one of its own is, so `radius` is the property now. `r` was a
     released name, so it stays as an accessor onto the same number rather
     than silently reading back undefined. */
  get r(): number {
    return this.radius;
  }

  set r(value: number) {
    this.radius = value;
  }

  /** Returns the circle as PostgreSQL prints it, such as `<(0,0),5>`. It casts back through `::circle`. */
  toString(): string {
    return `<(${this.x},${this.y}),${this.radius}>`;
  }

  /**
   * Returns the same text as `toString()`.
   *
   * Encoders that follow `pg`'s convention call this to turn the value
   * into a literal, so a value this client decoded can be handed straight
   * to one.
   */
  toPostgres(): string {
    return this.toString();
  }

  /**
   * Tells whether a value is a plain object with exactly the numeric keys
   * `x`, `y` and `radius` (or `r`), which the `circle` type accepts as a
   * parameter.
   *
   * @param v - The value to check.
   * @returns True for a plain circle-shaped object, false otherwise,
   *   including for a `Circle`.
   */
  static isCircleLike(v: any): boolean {
    return (
      isPlainObject(v) &&
      Object.keys(v).length === 3 &&
      isNum(v.x) &&
      isNum(v.y) &&
      (isNum(v.radius) || isNum(v.r))
    );
  }

  /**
   * Returns the radius of a `Circle` or a circle-shaped plain object.
   *
   * @param v - A `Circle`, the plain `{ x, y, radius }` object `pg` hands
   *   back, or the `{ x, y, r }` this client returned before the classes
   *   existed.
   * @returns `radius` when set, otherwise `r`.
   */
  static radiusOf(v: any): number {
    return v.radius ?? v.r;
  }
}

/**
 * The base class of `Box` and `LineSegment`: two points, given as four
 * coordinates.
 *
 * Use `Box` or `LineSegment`; this class only holds what they share.
 */
/* Two classes rather than one shared shape: as plain objects the two
   types were indistinguishable. Both types' isType() accepted
   `{x1, y1, x2, y2}`, so `determine()` answered `box` for every one of
   them and an lseg parameter could not be expressed at all. */
abstract class TwoPoints {
  /** The x coordinate of the first corner (`Box`) or endpoint (`LineSegment`). */
  x1: number;
  /** The y coordinate of the first corner or endpoint. */
  y1: number;
  /** The x coordinate of the opposite corner, or of the other endpoint. */
  x2: number;
  /** The y coordinate of the opposite corner, or of the other endpoint. */
  y2: number;

  /**
   * Creates the shape from two points.
   *
   * @param x1 - The x coordinate of the first corner or endpoint. Defaults to 0.
   * @param y1 - The y coordinate of the first corner or endpoint. Defaults to 0.
   * @param x2 - The x coordinate of the second corner or endpoint. Defaults to 0.
   * @param y2 - The y coordinate of the second corner or endpoint. Defaults to 0.
   */
  constructor(x1: number = 0, y1: number = 0, x2: number = 0, y2: number = 0) {
    this.x1 = x1;
    this.y1 = y1;
    this.x2 = x2;
    this.y2 = y2;
  }

  /**
   * Returns the same text as `toString()`.
   *
   * Encoders that follow `pg`'s convention call this to turn the value
   * into a literal, so a value this client decoded can be handed straight
   * to one.
   */
  toPostgres(): string {
    return this.toString();
  }

  /**
   * Tells whether a value is a plain object with exactly the numeric keys
   * `x1`, `y1`, `x2` and `y2`, which the `box` type accepts as a
   * parameter.
   *
   * @param v - The value to check.
   * @returns True for a plain four-coordinate object, false otherwise,
   *   including for a `Box` or a `LineSegment`.
   */
  static isTwoPointsLike(v: any): boolean {
    return (
      isPlainObject(v) &&
      Object.keys(v).length === 4 &&
      isNum(v.x1) &&
      isNum(v.y1) &&
      isNum(v.x2) &&
      isNum(v.y2)
    );
  }
}

/**
 * A PostgreSQL `box`: a rectangle given by two opposite corners.
 *
 * Columns of type `box` decode to a `Box`. As a parameter, a plain object
 * with exactly the keys `x1`, `y1`, `x2` and `y2`, all numbers, also goes
 * out as a `box`. For an `lseg`, use `LineSegment`.
 *
 * The server stores the upper-right corner first and the lower-left
 * second, whatever order you give: `box(point(0,0), point(1,1))` decodes
 * as `x1: 1, y1: 1, x2: 0, y2: 0`.
 *
 * @example
 * ```ts
 * const { rows } = await connection.query(
 *   'select box(point(0,0), point(1,1)) as b',
 *   { objectRows: true },
 * );
 * String(rows?.[0].b); // '(1,1),(0,0)'
 * ```
 */
export class Box extends TwoPoints {
  /** Returns the box as PostgreSQL prints it, such as `(1,1),(0,0)`. It casts back through `::box`. */
  toString(): string {
    return `(${this.x1},${this.y1}),(${this.x2},${this.y2})`;
  }
}

/**
 * A PostgreSQL `lseg`: the straight line between two points.
 *
 * Columns of type `lseg` decode to a `LineSegment`. Pass one for an
 * `lseg` parameter: a plain `{ x1, y1, x2, y2 }` object goes out as a
 * `box`.
 *
 * @example
 * ```ts
 * const s = new LineSegment(0, 0, 1, 1);
 * String(s); // '[(0,0),(1,1)]'
 * await connection.query('insert into roads(segment) values ($1)', {
 *   params: [s],
 * });
 * ```
 */
export class LineSegment extends TwoPoints {
  /** Returns the segment as PostgreSQL prints it, such as `[(0,0),(1,1)]`. It casts back through `::lseg`. */
  toString(): string {
    return `[(${this.x1},${this.y1}),(${this.x2},${this.y2})]`;
  }
}

/**
 * A PostgreSQL `line`: the infinite line Ax + By + C = 0, as its three
 * coefficients.
 *
 * Columns of type `line` decode to a `Line`. The server keeps only the
 * coefficients, whatever form the literal took: `line '((0,0),(1,1))'`
 * comes back as `{1,-1,0}`. As a parameter, a plain object with exactly
 * the keys `a`, `b` and `c`, all numbers, works too.
 *
 * @example
 * ```ts
 * const { rows } = await connection.query(
 *   "select line '((0,0),(1,1))' as l",
 *   { objectRows: true },
 * );
 * const { a, b, c } = rows?.[0].l; // 1, -1, 0
 * ```
 */
/* The class carries the coefficients because that is what PostgreSQL
   stores and prints. A pair of points would be a second, lossy spelling
   of the same thing, since a line through them is not the points. */
export class Line {
  /** The coefficient A. */
  a: number;
  /** The coefficient B. */
  b: number;
  /** The coefficient C. */
  c: number;

  /**
   * Creates a line from its coefficients.
   *
   * @param a - The coefficient A. Defaults to 0.
   * @param b - The coefficient B. Defaults to 0.
   * @param c - The coefficient C. Defaults to 0.
   */
  constructor(a: number = 0, b: number = 0, c: number = 0) {
    this.a = a;
    this.b = b;
    this.c = c;
  }

  /** Returns the line as PostgreSQL prints it, such as `{1,-1,0}`. It casts back through `::line`. */
  toString(): string {
    return `{${this.a},${this.b},${this.c}}`;
  }

  /**
   * Returns the same text as `toString()`.
   *
   * Encoders that follow `pg`'s convention call this to turn the value
   * into a literal, so a value this client decoded can be handed straight
   * to one.
   */
  toPostgres(): string {
    return this.toString();
  }

  /**
   * Tells whether a value is a plain object with exactly the numeric keys
   * `a`, `b` and `c`, which the `line` type accepts as a parameter.
   *
   * @param v - The value to check.
   * @returns True for a plain `{ a, b, c }` object, false otherwise,
   *   including for a `Line`.
   */
  static isLineLike(v: any): boolean {
    return (
      isPlainObject(v) &&
      Object.keys(v).length === 3 &&
      isNum(v.a) &&
      isNum(v.b) &&
      isNum(v.c)
    );
  }
}

/**
 * The base class of `Path` and `Polygon`: a list of points.
 *
 * Use `Path` or `Polygon`; this class only holds what they share.
 */
/* Two classes rather than one for the same reason as `Box` and
   `LineSegment`: the values are indistinguishable by shape, so only the
   class can say which type a parameter is meant for. */
abstract class PointList {
  /** The points, in order. */
  points: Point[];

  /**
   * Creates the list from points.
   *
   * @param points - The points, in order. Plain `{x, y}` objects are
   *   accepted and converted to `Point`s. Defaults to an empty list.
   */
  constructor(points: (Point | { x: number; y: number })[] = []) {
    this.points = points.map(p =>
      p instanceof Point ? p : new Point(p.x, p.y),
    );
  }

  /**
   * Returns the same text as `toString()`.
   *
   * Encoders that follow `pg`'s convention call this to turn the value
   * into a literal, so a value this client decoded can be handed straight
   * to one.
   */
  toPostgres(): string {
    return this.toString();
  }

  protected join(): string {
    let out = '';
    const l = this.points.length;
    let i: number;
    for (i = 0; i < l; i++) {
      if (i) out += ',';
      out += this.points[i].toString();
    }
    return out;
  }
}

/**
 * A PostgreSQL `path`: a series of points, open or closed.
 *
 * Columns of type `path` decode to a `Path`. To send one, build a `Path`:
 * a plain array of points goes out as an array parameter (`point[]`).
 *
 * Things to know:
 *
 * - Paths are closed by default, as in PostgreSQL: `path '1,2,3,4'`
 *   comes back closed.
 * - `isClosed` is part of the value. The server stores it and prints
 *   `[...]` for an open path and `(...)` for a closed one.
 *
 * @example
 * ```ts
 * const route = new Path(
 *   [
 *     { x: 0, y: 0 },
 *     { x: 1, y: 1 },
 *   ],
 *   false,
 * );
 * String(route); // '[(0,0),(1,1)]'
 * await connection.query('insert into routes(track) values ($1)', {
 *   params: [route],
 * });
 * ```
 */
export class Path extends PointList {
  /** Whether the path is closed. An open path prints `[...]`, a closed one `(...)`. */
  isClosed: boolean;

  /**
   * Creates a path.
   *
   * @param points - The points, in order. Plain `{x, y}` objects are
   *   accepted and converted to `Point`s. Defaults to an empty list.
   * @param isClosed - Whether the path is closed. Defaults to true.
   */
  constructor(
    points: (Point | { x: number; y: number })[] = [],
    isClosed: boolean = true,
  ) {
    super(points);
    this.isClosed = isClosed;
  }

  /** Returns the path as PostgreSQL prints it: `[...]` when open, `(...)` when closed. It casts back through `::path`. */
  toString(): string {
    const inner = this.join();
    return this.isClosed ? `(${inner})` : `[${inner}]`;
  }
}

/**
 * A PostgreSQL `polygon`: a closed series of points.
 *
 * Columns of type `polygon` decode to a `Polygon`. To send one, build a
 * `Polygon`: a plain array of points goes out as an array parameter
 * (`point[]`).
 *
 * @example
 * ```ts
 * const area = new Polygon([
 *   { x: 0, y: 0 },
 *   { x: 1, y: 0 },
 *   { x: 1, y: 1 },
 * ]);
 * String(area); // '((0,0),(1,0),(1,1))'
 * await connection.query('insert into parcels(shape) values ($1)', {
 *   params: [area],
 * });
 * ```
 */
export class Polygon extends PointList {
  /** Returns the polygon as PostgreSQL prints it, such as `((0,0),(1,0),(1,1))`. It casts back through `::polygon`. */
  toString(): string {
    return `(${this.join()})`;
  }
}

export { PointList, TwoPoints };
