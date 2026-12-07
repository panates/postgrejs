import { expect } from 'expect';
import {
  type Connection,
  type CopyRow,
  type CopyRowSource,
  LargeObjectMode,
  parseDate,
  type PgDateStyle,
  type ProtocolNegotiation,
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

  it('should export ProtocolNegotiation, the type of Connection.protocolNegotiation', () => {
    // The getter's type was Protocol.NegotiateProtocolVersionMessage, from a
    // namespace the package does not export, so a caller could not name it.
    const read = (connection: Connection): number | undefined => {
      const negotiation: ProtocolNegotiation | undefined =
        connection.protocolNegotiation;
      return negotiation?.supportedVersionMinor;
    };
    const negotiation: ProtocolNegotiation = {
      supportedVersionMinor: 0,
      unrecognizedOptions: ['_pq_.test'],
    };
    expect(negotiation.unrecognizedOptions).toStrictEqual(['_pq_.test']);
    expect(typeof read).toStrictEqual('function');
  });

  it('should take any LargeObjectMode in createLargeObject() and openLargeObject()', () => {
    // A default of LargeObjectMode.read once narrowed the parameter to that
    // one constant, so passing write or readWrite did not compile.
    const use = async (connection: Connection) => {
      await connection.createLargeObject(LargeObjectMode.read);
      await connection.createLargeObject(LargeObjectMode.write);
      await connection.openLargeObject(1, LargeObjectMode.write);
      await connection.openLargeObject(1, LargeObjectMode.readWrite);
    };
    expect(typeof use).toStrictEqual('function');
  });
});
