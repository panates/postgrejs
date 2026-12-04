import { expect } from 'expect';
import {
  type CopyRow,
  type CopyRowSource,
  parseDate,
  type PgDateStyle,
} from 'postgrejs';

/*
 * Types that appear in a public signature must be importable from the
 * package, or a caller cannot name them. The type-check of this file is
 * the actual test; the runtime checks only use the values.
 */
describe('Public types', () => {
  it('should export PgDateStyle, the type of the dateStyle parameter', () => {
    const style: PgDateStyle = { style: 'SQL', dayFirst: true };
    expect(parseDate('05/03/2024', true, style)).toStrictEqual(
      new Date(Date.UTC(2024, 2, 5)),
    );
  });

  it('should export CopyRow and CopyRowSource, the rows copyFromRows() takes', () => {
    const rows: CopyRow[] = [[1, 'a'], { id: 2, name: 'b' }];
    const source: CopyRowSource = rows;
    expect([...(source as Iterable<CopyRow>)]).toHaveLength(2);
  });
});
