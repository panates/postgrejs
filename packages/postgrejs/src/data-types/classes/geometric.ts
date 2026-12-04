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
 * A `point`: one position.
 *
 * A plain object with exactly the keys `x` and `y`, both numbers, is
 * also accepted as a `point` parameter.
 */
export class Point {
  /** The x coordinate. */
  x: number;
  /** The y coordinate. */
  y: number;

  /**
   * @param x - The x coordinate. Defaults to 0.
   * @param y - The y coordinate. Defaults to 0.
   */
  constructor(x: number = 0, y: number = 0) {
    this.x = x;
    this.y = y;
  }

  /** As PostgreSQL prints it, so it casts back through `::point`. */
  toString(): string {
    return `(${this.x},${this.y})`;
  }

  /**
   * The literal PostgreSQL reads back, for an encoder that asks the value
   * how to write itself - `pg`'s convention, and the reason a value this
   * client decoded can be handed straight to one.
   */
  toPostgres(): string {
    return this.toString();
  }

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
 * A `circle`: a centre and a radius.
 *
 * A plain object with exactly the keys `x`, `y` and `radius` (or `r`),
 * all numbers, is also accepted as a `circle` parameter.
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
   * The radius under the name this client used up to 3.9. `pg` spells it
   * `radius`, and a value decoded here should be usable wherever one of
   * its own is, so `radius` is what the property is now - but `r` was a
   * released name, so it stays as an accessor onto the same number
   * rather than silently reading back undefined.
   *
   * @deprecated use `radius`
   */
  get r(): number {
    return this.radius;
  }

  set r(value: number) {
    this.radius = value;
  }

  /** As PostgreSQL prints it, so it casts back through `::circle`. */
  toString(): string {
    return `<(${this.x},${this.y}),${this.radius}>`;
  }

  /**
   * The literal PostgreSQL reads back, for an encoder that asks the value
   * how to write itself - `pg`'s convention, and the reason a value this
   * client decoded can be handed straight to one.
   */
  toPostgres(): string {
    return this.toString();
  }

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
   * The radius of anything isCircleLike() accepts: a Circle, the plain
   * `{x, y, radius}` object `pg` hands back, or the `{x, y, r}` that was
   * this client's own shape before the classes existed.
   */
  static radiusOf(v: any): number {
    return v.radius ?? v.r;
  }
}

/**
 * Two corners, which is how both `box` and `lseg` are carried - and why
 * they are two classes rather than one shared shape. They were
 * indistinguishable as plain objects: both types' isType() accepted
 * `{x1, y1, x2, y2}`, so `determine()` answered `box` for every one of
 * them and an lseg parameter could not be expressed at all.
 */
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
   * The literal PostgreSQL reads back, for an encoder that asks the value
   * how to write itself - `pg`'s convention, and the reason a value this
   * client decoded can be handed straight to one.
   */
  toPostgres(): string {
    return this.toString();
  }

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
 * A `box`: a rectangle given by two opposite corners.
 *
 * PostgreSQL normalizes the corners on the way in, upper-right first and
 * lower-left second, so `box(point(0,0), point(1,1))` decodes as
 * `x1: 1, y1: 1, x2: 0, y2: 0`. That reordering is the server's.
 *
 * A plain object with exactly the keys `x1`, `y1`, `x2` and `y2`, all
 * numbers, is also accepted as a parameter, and always goes out as a
 * `box`. An `lseg` parameter needs a `LineSegment`.
 */
export class Box extends TwoPoints {
  /** As PostgreSQL prints it, so it casts back through `::box`. */
  toString(): string {
    return `(${this.x1},${this.y1}),(${this.x2},${this.y2})`;
  }
}

/**
 * An `lseg`: the straight line between two points.
 *
 * Pass a `LineSegment` for an `lseg` parameter: a plain
 * `{x1, y1, x2, y2}` object goes out as a `box`.
 */
export class LineSegment extends TwoPoints {
  /** As PostgreSQL prints it, so it casts back through `::lseg`. */
  toString(): string {
    return `[(${this.x1},${this.y1}),(${this.x2},${this.y2})]`;
  }
}

/**
 * A `line`: the infinite line Ax + By + C = 0.
 *
 * PostgreSQL stores and prints the three coefficients whatever form the
 * literal took - `line '((0,0),(1,1))'` comes back as `{1,-1,0}` - so
 * that is what this carries. A pair of points would be a second, lossy
 * spelling of the same thing, since a line through them is not the
 * points.
 *
 * A plain object with exactly the keys `a`, `b` and `c`, all numbers, is
 * also accepted as a `line` parameter.
 */
export class Line {
  /** The coefficient A. */
  a: number;
  /** The coefficient B. */
  b: number;
  /** The coefficient C. */
  c: number;

  /**
   * @param a - The coefficient A. Defaults to 0.
   * @param b - The coefficient B. Defaults to 0.
   * @param c - The coefficient C. Defaults to 0.
   */
  constructor(a: number = 0, b: number = 0, c: number = 0) {
    this.a = a;
    this.b = b;
    this.c = c;
  }

  /** As PostgreSQL prints it, so it casts back through `::line`. */
  toString(): string {
    return `{${this.a},${this.b},${this.c}}`;
  }

  /**
   * The literal PostgreSQL reads back, for an encoder that asks the value
   * how to write itself - `pg`'s convention, and the reason a value this
   * client decoded can be handed straight to one.
   */
  toPostgres(): string {
    return this.toString();
  }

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
 * The list of points `path` and `polygon` share. They are two classes
 * rather than one for the same reason `Box` and `LineSegment` are: the
 * values are indistinguishable by shape, so only the class can say which
 * type a parameter is meant for.
 */
abstract class PointList {
  /** The points, in order. */
  points: Point[];

  /**
   * @param points - The points, in order. Plain `{x, y}` objects are
   *   accepted and converted to `Point`s. Defaults to an empty list.
   */
  constructor(points: (Point | { x: number; y: number })[] = []) {
    this.points = points.map(p =>
      p instanceof Point ? p : new Point(p.x, p.y),
    );
  }

  /**
   * The literal PostgreSQL reads back, for an encoder that asks the value
   * how to write itself - `pg`'s convention, and the reason a value this
   * client decoded can be handed straight to one.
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
 * A `path`: a series of points, open or closed.
 *
 * Closed is the default because it is PostgreSQL's - a literal written
 * without brackets, `path '1,2,3,4'`, comes back closed. The flag is
 * part of the value and not a formatting choice: the server stores it
 * and prints `[...]` for an open path against `(...)` for a closed one.
 *
 * A plain array of points is not accepted as a `path` parameter:
 * `determine()` reads an array as an array parameter (`point[]`), so
 * construct a `Path` explicitly.
 */
export class Path extends PointList {
  /** Whether the path is closed. An open path prints `[...]`, a closed one `(...)`. */
  isClosed: boolean;

  /**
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

  /** As PostgreSQL prints it, so it casts back through `::path`. */
  toString(): string {
    const inner = this.join();
    return this.isClosed ? `(${inner})` : `[${inner}]`;
  }
}

/**
 * A `polygon`: a closed series of points.
 *
 * A plain array of points is not accepted as a `polygon` parameter:
 * `determine()` reads an array as an array parameter (`point[]`), so
 * construct a `Polygon` explicitly.
 */
export class Polygon extends PointList {
  /** As PostgreSQL prints it, so it casts back through `::polygon`. */
  toString(): string {
    return `(${this.join()})`;
  }
}

export { PointList, TwoPoints };
