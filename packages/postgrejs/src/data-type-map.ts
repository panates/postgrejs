import { DataTypeOIDs } from './constants.js';
import {
  ArrayBitType,
  ArrayVarbitType,
  BitType,
  VarbitType,
} from './data-types/bit-type.js';
import { ArrayBoolType, BoolType } from './data-types/bool-type.js';
import { ArrayBoxType, BoxType } from './data-types/box-type.js';
import { ArrayByteaType, ByteaType } from './data-types/bytea-type.js';
import { ArrayCharType, CharType } from './data-types/char-type.js';
import { ArrayCircleType, CircleType } from './data-types/circle-type.js';
import {
  getTypeOid,
  REQUIRES_TYPE_OID,
} from './data-types/classes/type-oid.js';
import { ArrayDateType, DateType } from './data-types/date-type.js';
import { ArrayFloat4Type, Float4Type } from './data-types/float4-type.js';
import { ArrayFloat8Type, Float8Type } from './data-types/float8-type.js';
import {
  ArrayCidrType,
  ArrayInetType,
  CidrType,
  InetType,
} from './data-types/inet-type.js';
import { ArrayInt2Type, Int2Type } from './data-types/int2-type.js';
import {
  ArrayInt2VectorType,
  Int2VectorType,
} from './data-types/int2-vector-type.js';
import { ArrayInt4Type, Int4Type } from './data-types/int4-type.js';
import { ArrayInt8Type, Int8Type } from './data-types/int8-type.js';
import { ArrayIntervalType, IntervalType } from './data-types/interval-type.js';
import { ArrayJsonType, JsonType } from './data-types/json-type.js';
import { ArrayJsonbType, JsonbType } from './data-types/jsonb-type.js';
import { ArrayJsonPathType, JsonPathType } from './data-types/jsonpath-type.js';
import { ArrayLineType, LineType } from './data-types/line-type.js';
import { ArrayLsegType, LsegType } from './data-types/lseg-type.js';
import {
  ArrayMacaddr8Type,
  ArrayMacaddrType,
  Macaddr8Type,
  MacaddrType,
} from './data-types/macaddr-type.js';
import { ArrayMoneyType, MoneyType } from './data-types/money-type.js';
import { ArrayNumericType, NumericType } from './data-types/numeric-type.js';
import { ArrayOidType, OidType } from './data-types/oid-type.js';
import {
  ArrayOidVectorType,
  OidVectorType,
} from './data-types/oid-vector-type.js';
import {
  ArrayPathType,
  ArrayPolygonType,
  PathType,
  PolygonType,
} from './data-types/path-type.js';
import { ArrayPgLsnType, PgLsnType } from './data-types/pg-lsn-type.js';
import { ArrayPointType, PointType } from './data-types/point-type.js';
import { RangeTypes } from './data-types/range-type.js';
import {
  ArrayPgSnapshotType,
  ArrayTxidSnapshotType,
  PgSnapshotType,
  TxidSnapshotType,
} from './data-types/snapshot-type.js';
import { ArrayTidType, TidType } from './data-types/tid-type.js';
import { ArrayTimeType, TimeType } from './data-types/time-type.js';
import {
  ArrayTimestampType,
  TimestampType,
} from './data-types/timestamp-type.js';
import {
  ArrayTimestamptzType,
  TimestamptzType,
} from './data-types/timestamptz-type.js';
import { ArrayTimeTzType, TimeTzType } from './data-types/timetz-type.js';
import {
  ArrayTsQueryType,
  ArrayTsVectorType,
  TsQueryType,
  TsVectorType,
} from './data-types/tsvector-type.js';
import { ArrayUuidType, UuidType } from './data-types/uuid-type.js';
import { ArrayVarcharType, VarcharType } from './data-types/varchar-type.js';
import {
  ArrayCidType,
  ArrayXid8Type,
  ArrayXidType,
  CidType,
  Xid8Type,
  XidType,
} from './data-types/xid-type.js';
import type { DataType } from './interfaces/data-type.js';
import type { OID } from './types.js';
import { arrayLeaf } from './util/array-leaf.js';

/**
 * Which `DataType` answers for which OID.
 *
 * `GlobalTypeMap` is the one every connection uses unless it was given
 * its own, and it already holds every type this client knows. A caller
 * registers into it to add a type - a PostGIS geometry, a composite of
 * their own - or copies it and registers into the copy to change one
 * type for one connection without touching anyone else's.
 *
 * ```ts
 * const typeMap = new DataTypeMap(GlobalTypeMap);
 * typeMap.register(MyGeometryType);
 * const connection = new Connection({ ...config, typeMap });
 * ```
 */
export class DataTypeMap {
  protected _inferScalars: DataType[] = [];
  protected _inferArrays: DataType[] = [];
  private _itemsByOID: Record<OID, DataType> = {};
  private _items: DataType[] = [];

  /**
   * Creates an empty map, or a copy of another one, so a connection can
   * start from GlobalTypeMap and override a type or two without touching
   * the global one.
   *
   * @param other - An existing map to copy the registered types from.
   *   Registering on the copy later does not change `other`.
   */
  /* Both indexes have to be copied. `_items` alone is what `determine()`
     walks, but every decode goes through `get()`, which reads
     `_itemsByOID` - a copy carrying only the first one answers `undefined`
     for every OID, and get-parsers.ts then falls back to its default
     parser, handing the caller raw Buffers instead of decoded values with
     nothing reported. */
  constructor(other?: DataTypeMap) {
    if (other instanceof DataTypeMap) {
      this._items = [...other._items];
      this._itemsByOID = { ...other._itemsByOID };
      // Shared, not copied: they are rebuilt wholesale by register(),
      // so a copy that registers nothing never diverges and one that
      // does gets its own pair then.
      this._inferScalars = other._inferScalars;
      this._inferArrays = other._inferArrays;
    }
  }

  /**
   * The type registered for an OID.
   *
   * @param oid - The type to look up.
   * @returns Its `DataType`, or `undefined` when nothing is registered -
   * in which case values of that type come back as raw `Buffer`s.
   */
  get(oid: OID): DataType {
    return this._itemsByOID[oid];
  }

  /**
   * Registers a type, or replaces the one already holding its OID.
   *
   * The array counterpart is its own registration: register both to have
   * both read and written.
   *
   * @param dataTypes - The type, or several at once.
   */
  register(dataTypes: DataType | DataType[]): void {
    dataTypes = Array.isArray(dataTypes) ? dataTypes : [dataTypes];
    for (const t of dataTypes) {
      this._itemsByOID[t.oid] = t;
      const i = this._items.findIndex(tt => tt.oid === t.oid);
      if (i >= 0) this._items[i] = t;
      else this._items.push(t);
    }
    this._rebuildInferenceLists();
  }

  /**
   * The two lists determine() actually walks, newest-registered first.
   *
   * A value is either an array or it is not, so half of `_items` can
   * never match it - and the half that can is the smaller one: of 127
   * registered types, a plain number used to be tested against 22 and
   * skipped past 105. Rebuilt on registration, which happens at startup
   * and hardly ever again, so the walk itself reads a list that is
   * already only what it needs.
   *
   * A type that is not inferrable is left out of both: determine() may
   * never pick it, however well its isType matches.
   */
  protected _rebuildInferenceLists(): void {
    const scalars: DataType[] = [];
    const arrays: DataType[] = [];
    let i: number;
    let t: DataType;
    // Built back to front, so index 0 is the newest registration and the
    // walk runs forward - which is the direction a JS array is fastest
    // to read and the one that needs no length arithmetic per step.
    for (i = this._items.length - 1; i >= 0; i--) {
      t = this._items[i];
      if (t.inferrable === false) continue;
      (t.elementsOID ? arrays : scalars).push(t);
    }
    this._inferScalars = scalars;
    this._inferArrays = arrays;
  }

  /**
   * Guesses the PostgreSQL type OID for a JavaScript value, by asking each
   * registered type's `isType()` in turn, most recently registered first,
   * until one claims it.
   *
   * A value that carries its own OID, such as a `Range` decoded from a
   * query, answers that OID without the search. An array is typed from
   * its first element that is not null or undefined, looking inside nested
   * arrays, and is matched only against array types. Types registered
   * with `inferrable: false` are never picked.
   *
   * Query parameters do not go through this when they are a string, a
   * `Date`, or an array of numbers, bigints, strings or `Date`s: those
   * are sent with no declared type, for the server to resolve from where
   * they appear. A number with a fractional part is declared `numeric`
   * rather than the `float8` this answers. Called directly, it still answers for them -
   * `GlobalTypeMap.determine([1, 2])` is `DataTypeOIDs._int4`.
   *
   * @param value - The value to find a type for.
   * @returns The type's OID, or `DataTypeOIDs.unknown` when `value` is
   *   null or undefined or no registered type claims it.
   * @throws TypeError - When `value` is an instance of a class that cannot
   *   be typed by shape, such as a `Range` built without an OID, and the
   *   value carries no OID.
   */
  determine(value: any): OID {
    if (value == null) return DataTypeOIDs.unknown;
    if (typeof value === 'object') {
      // A value that already knows which type it came from says so,
      // rather than being matched by shape - which is the only thing
      // that can work when several types share one JavaScript class.
      const carried = getTypeOid(value);
      if (carried !== undefined) return carried;
      const ctor = (value as { constructor?: Record<symbol, unknown> })
        .constructor;
      if (ctor && ctor[REQUIRES_TYPE_OID]) {
        // Checked before the walk below rather than after it: JsonType
        // takes any object, so left to the walk this value would quietly
        // go out declared `json` and come back looking right.
        throw new TypeError(
          `A ${(ctor as { name?: string }).name} carries no type OID, and ` +
            'which PostgreSQL type it is cannot be told from the value - ' +
            'give it one (`new Range(lower, upper, bounds, oid)`) or name ' +
            'it at the call site (`new BindParam(oid, value)`)',
        );
      }
    }
    // An array is typed from the first value inside it that is actually
    // a value: `value[0]` answers `_int2vector` for [[1, 2], [3, 4]],
    // because the first element is itself an array and a vector is the
    // one registered type an array of numbers matches, and answers
    // nothing at all for [null, 2, 3].
    const valueIsArray = Array.isArray(value);
    const candidates = valueIsArray ? this._inferArrays : this._inferScalars;
    const v = valueIsArray ? arrayLeaf(value) : value;
    // Newest-registered first, so a later registration of the same OID
    // wins - see _rebuildInferenceLists() for how the order is kept.
    const l = candidates.length;
    let i: number;
    let t: DataType;
    for (i = 0; i < l; i++) {
      t = candidates[i];
      if (t.isType(v)) return t.oid;
    }
    return DataTypeOIDs.unknown;
  }
}

/**
 * The map every connection reads unless it was given one of its own -
 * already holding every type this client knows.
 *
 * Registering here changes what every connection in the process does,
 * which is what makes it the place for a type the whole application
 * shares, and the wrong place for one connection's exception.
 */
export const GlobalTypeMap = new DataTypeMap();

GlobalTypeMap.register([OidType, ArrayOidType]);
GlobalTypeMap.register([OidVectorType, ArrayOidVectorType]);
GlobalTypeMap.register([JsonbType, ArrayJsonbType]);
GlobalTypeMap.register([JsonType, ArrayJsonType]);

GlobalTypeMap.register([BoolType, ArrayBoolType]);
GlobalTypeMap.register([NumericType, ArrayNumericType]);
// Registered after numeric and not inferrable: a JavaScript number is
// never money by shape, and the type is reached by naming it.
GlobalTypeMap.register([MoneyType, ArrayMoneyType]);
GlobalTypeMap.register([Float4Type, ArrayFloat4Type]);
GlobalTypeMap.register([Float8Type, ArrayFloat8Type]);
GlobalTypeMap.register([Int2Type, ArrayInt2Type]);
GlobalTypeMap.register([Int4Type, ArrayInt4Type]);
GlobalTypeMap.register([Int8Type, ArrayInt8Type]);

GlobalTypeMap.register([ByteaType, ArrayByteaType]);
GlobalTypeMap.register([CircleType, ArrayCircleType]);
GlobalTypeMap.register([PointType, ArrayPointType]);
GlobalTypeMap.register([LsegType, ArrayLsegType]);
GlobalTypeMap.register([BoxType, ArrayBoxType]);
GlobalTypeMap.register([LineType, ArrayLineType]);
GlobalTypeMap.register([PathType, ArrayPathType]);
GlobalTypeMap.register([PolygonType, ArrayPolygonType]);

GlobalTypeMap.register([Int2VectorType, ArrayInt2VectorType]);

GlobalTypeMap.register({
  ...VarcharType,
  name: 'bpchar',
  oid: DataTypeOIDs.bpchar,
});
GlobalTypeMap.register({
  ...ArrayVarcharType,
  name: '_bpchar',
  oid: DataTypeOIDs._bpchar,
  elementsOID: DataTypeOIDs.bpchar,
});

GlobalTypeMap.register({
  ...VarcharType,
  name: 'name',
  oid: DataTypeOIDs.name,
});
GlobalTypeMap.register({
  ...ArrayVarcharType,
  name: '_name',
  oid: DataTypeOIDs._name,
  elementsOID: DataTypeOIDs.name,
});

GlobalTypeMap.register({
  ...VarcharType,
  name: 'text',
  oid: DataTypeOIDs.text,
});
GlobalTypeMap.register({
  ...ArrayVarcharType,
  name: '_text',
  oid: DataTypeOIDs._text,
  elementsOID: DataTypeOIDs.text,
});
GlobalTypeMap.register({ ...VarcharType, name: 'xml', oid: DataTypeOIDs.xml });
GlobalTypeMap.register({
  ...ArrayVarcharType,
  name: '_xml',
  oid: DataTypeOIDs._xml,
  elementsOID: DataTypeOIDs.xml,
});
// `refcursor` is a cursor's name and `pg_node_tree` a catalog blob, and
// both are literally text on the wire - `refcursor`'s own typsend is
// textsend. Registered before varchar the way bpchar and the rest are,
// and marked uninferrable on top of that: a plain string is not evidence
// of either, and sending one declared `refcursor` where `text` was meant
// would be refused by the server.
GlobalTypeMap.register({
  ...VarcharType,
  name: 'refcursor',
  oid: DataTypeOIDs.refcursor,
  inferrable: false,
});
GlobalTypeMap.register({
  ...ArrayVarcharType,
  name: '_refcursor',
  oid: DataTypeOIDs._refcursor,
  elementsOID: DataTypeOIDs.refcursor,
  inferrable: false,
});
// pg_node_tree has no array type of its own.
GlobalTypeMap.register({
  ...VarcharType,
  name: 'pg_node_tree',
  oid: DataTypeOIDs.pg_node_tree,
  inferrable: false,
});

GlobalTypeMap.register([VarcharType, ArrayVarcharType]);
GlobalTypeMap.register([UuidType, ArrayUuidType]);
GlobalTypeMap.register([CharType, ArrayCharType]);

GlobalTypeMap.register([TimestamptzType, ArrayTimestamptzType]);
GlobalTypeMap.register([TimeType, ArrayTimeType]);
GlobalTypeMap.register([TimeTzType, ArrayTimeTzType]);
GlobalTypeMap.register([DateType, ArrayDateType]);
GlobalTypeMap.register([TimestampType, ArrayTimestampType]);
GlobalTypeMap.register([IntervalType, ArrayIntervalType]);
GlobalTypeMap.register(RangeTypes);

GlobalTypeMap.register([InetType, ArrayInetType]);
GlobalTypeMap.register([CidrType, ArrayCidrType]);
GlobalTypeMap.register([BitType, ArrayBitType]);
GlobalTypeMap.register([VarbitType, ArrayVarbitType]);
GlobalTypeMap.register([JsonPathType, ArrayJsonPathType]);
GlobalTypeMap.register([TsVectorType, ArrayTsVectorType]);
GlobalTypeMap.register([TsQueryType, ArrayTsQueryType]);
GlobalTypeMap.register([XidType, ArrayXidType]);
GlobalTypeMap.register([Xid8Type, ArrayXid8Type]);
GlobalTypeMap.register([CidType, ArrayCidType]);
GlobalTypeMap.register([TidType, ArrayTidType]);
GlobalTypeMap.register([PgLsnType, ArrayPgLsnType]);
GlobalTypeMap.register([PgSnapshotType, ArrayPgSnapshotType]);
GlobalTypeMap.register([TxidSnapshotType, ArrayTxidSnapshotType]);
GlobalTypeMap.register([MacaddrType, ArrayMacaddrType]);
GlobalTypeMap.register([Macaddr8Type, ArrayMacaddr8Type]);
