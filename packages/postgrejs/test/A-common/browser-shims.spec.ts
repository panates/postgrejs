import crypto from 'node:crypto';
import { expect } from 'expect';
import { md5 } from '../../browser/md5.js';
import { createHash } from '../../browser/shims/crypto.js';
import { WorkerdSocket } from '../../browser/shims/workerd-socket.js';

/**
 * The MD5 the browser build carries, since WebCrypto has none. Node keeps
 * node:crypto, so this is checked against it as well as against the RFC.
 */
describe('browser build: MD5', () => {
  const hex = (b: Uint8Array) => Buffer.from(b).toString('hex');

  it('should match the RFC 1321 test suite', () => {
    const suite: Record<string, string> = {
      '': 'd41d8cd98f00b204e9800998ecf8427e',
      a: '0cc175b9c0f1b6a831c399e269772661',
      abc: '900150983cd24fb0d6963f7d28e17f72',
      'message digest': 'f96b697d7cb7938d525a2f31aaf161d0',
      abcdefghijklmnopqrstuvwxyz: 'c3fcd3d76192e4007dfb496cca67e13b',
      ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789:
        'd174ab98d277d9f5a5611c2c9f419d9f',
      '12345678901234567890123456789012345678901234567890123456789012345678901234567890':
        '57edf4a22be3c955ac49da2e2107b67a',
    };
    for (const [message, digest] of Object.entries(suite))
      expect([message, hex(md5(Buffer.from(message)))]).toStrictEqual([
        message,
        digest,
      ]);
  });

  it('should agree with node:crypto on every length across several blocks', () => {
    // 0 to 200 bytes crosses the 55/56/64-byte padding edges three times.
    for (let n = 0; n <= 200; n++) {
      const input = crypto.randomBytes(n);
      expect([n, hex(md5(input))]).toStrictEqual([
        n,
        crypto.createHash('md5').update(input).digest('hex'),
      ]);
    }
  });

  it("should answer the createHash('md5') calls the driver makes", () => {
    // What MD5 password authentication computes: md5(password + user),
    // then md5 of that hex plus the server's 4-byte salt.
    const inner = createHash('md5').update('secretalice', 'utf8').digest('hex');
    const salt = Buffer.from([1, 2, 3, 4]);
    const outer = createHash('md5')
      .update(Buffer.concat([Buffer.from(inner), salt]))
      .digest('hex');
    const node = (x: string | Buffer) =>
      crypto.createHash('md5').update(x).digest('hex');
    expect(inner).toStrictEqual(node('secretalice'));
    expect(outer).toStrictEqual(
      node(Buffer.concat([Buffer.from(inner), salt])),
    );
    expect(
      Buffer.isBuffer(createHash('md5').update('x').digest()),
    ).toStrictEqual(true);
  });

  it('should refuse any other algorithm', () => {
    expect(() => createHash('sha256')).toThrow(/not available in the browser/);
  });
});

describe('browser build: Cloudflare Workers socket', () => {
  it('should refuse to be constructed and match no socket', () => {
    expect(() => new WorkerdSocket()).toThrow(/no Cloudflare Workers socket/);
    expect({} instanceof WorkerdSocket).toBe(false);
  });
});
