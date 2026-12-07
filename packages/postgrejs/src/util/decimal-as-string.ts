import { DataTypeNames, DataTypeOIDs } from '../constants.js';
import type { DataMappingOptions } from '../interfaces/data-mapping-options.js';
import type { Maybe, OID } from '../types.js';

/**
 * The types the `decimalAsString` option can apply to: `numeric` and
 * `money`.
 */
/* These are the two whose wire format states a decimal exactly, rather
   than a double's nearest approximation of one. */
export const DecimalAsStringOIDs: readonly OID[] = Object.freeze([
  DataTypeOIDs.numeric,
  DataTypeOIDs.money,
]);

/**
 * Returns whether values of type `oid` should decode to their exact decimal
 * string, according to the `decimalAsString` option.
 *
 * The data types call this while decoding. You need it only in a custom
 * data type that honors the same option.
 *
 * @example
 * ```ts
 * const options = { decimalAsString: [DataTypeOIDs.numeric] };
 * wantsDecimalString(options, DataTypeOIDs.numeric); // true
 * wantsDecimalString(options, DataTypeOIDs.money); // false
 * ```
 *
 * @param options - The data mapping options in effect, if any.
 * @param oid - The type being decoded.
 * @returns True when `decimalAsString` is `true`, or is an array that
 * holds `oid`.
 */
export function wantsDecimalString(
  options: Maybe<DataMappingOptions>,
  oid: OID,
): boolean {
  const v = options?.decimalAsString;
  if (v === undefined || v === false) return false;
  return v === true || v.includes(oid);
}

/**
 * Checks a `decimalAsString` value and throws if it names a type the
 * option cannot apply to.
 *
 * The driver calls this for each statement that sets the option. Call it
 * yourself to check a value from configuration early.
 *
 * @example
 * ```ts
 * validateDecimalAsString([DataTypeOIDs.numeric]); // passes
 * validateDecimalAsString([DataTypeOIDs.int4]); // throws TypeError
 * ```
 *
 * @param v - The option as the caller wrote it.
 * @throws TypeError When it is neither a boolean nor an array, or when it
 *   names an OID other than numeric (1700) or money (790).
 */
export function validateDecimalAsString(v: Maybe<boolean | OID[]>): void {
  if (v === undefined || typeof v === 'boolean') return;
  if (!Array.isArray(v))
    throw new TypeError(
      '`decimalAsString` is either a boolean or an array of OIDs, not ' +
        typeof v,
    );
  const l = v.length;
  let i: number;
  for (i = 0; i < l; i++)
    if (!DecimalAsStringOIDs.includes(v[i]))
      throw new TypeError(
        '`decimalAsString` accepts only numeric (1700) and money (790). ' +
          `Received ${v[i]}${DataTypeNames[v[i]] ? ' (' + DataTypeNames[v[i]] + ')' : ''}.`,
      );
}
