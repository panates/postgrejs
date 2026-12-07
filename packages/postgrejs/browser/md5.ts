/**
 * MD5 of some bytes, as RFC 1321 defines it.
 *
 * @param input - The bytes to hash.
 * @returns The 16-byte digest.
 */
/* Only for the browser build, where WebCrypto has no MD5 at all, and only
   for PostgreSQL's MD5 password authentication: one hash of a few dozen
   bytes per connection, so a plain implementation is fast enough. Node
   keeps node:crypto; test/A-common/browser-md5.spec.ts checks this one
   against it and against the RFC's own test suite. */
export function md5(input: Uint8Array): Uint8Array {
  const length = input.length;
  // Message, a 1 bit, zeros, then the bit length as a 64-bit little-endian.
  const blocks = ((length + 8) >>> 6) + 1;
  const words = new Uint32Array(blocks * 16);
  for (let i = 0; i < length; i++) words[i >>> 2] |= input[i] << ((i & 3) << 3);
  words[length >>> 2] |= 0x80 << ((length & 3) << 3);
  words[blocks * 16 - 2] = (length * 8) >>> 0;
  words[blocks * 16 - 1] = Math.floor(length / 0x20000000);

  let a = 0x67452301;
  let b = 0xefcdab89;
  let c = 0x98badcfe;
  let d = 0x10325476;
  for (let block = 0; block < blocks; block++) {
    const x = block * 16;
    const aa = a;
    const bb = b;
    const cc = c;
    const dd = d;
    for (let i = 0; i < 64; i++) {
      let f: number;
      let g: number;
      if (i < 16) {
        f = (b & c) | (~b & d);
        g = i;
      } else if (i < 32) {
        f = (d & b) | (~d & c);
        g = (5 * i + 1) & 15;
      } else if (i < 48) {
        f = b ^ c ^ d;
        g = (3 * i + 5) & 15;
      } else {
        f = c ^ (b | ~d);
        g = (7 * i) & 15;
      }
      const sum = (a + f + K[i] + words[x + g]) | 0;
      a = d;
      d = c;
      c = b;
      b = (b + ((sum << S[i]) | (sum >>> (32 - S[i])))) | 0;
    }
    a = (a + aa) | 0;
    b = (b + bb) | 0;
    c = (c + cc) | 0;
    d = (d + dd) | 0;
  }

  const out = new Uint8Array(16);
  const result = [a, b, c, d];
  for (let i = 0; i < 16; i++)
    out[i] = (result[i >>> 2] >>> ((i & 3) << 3)) & 0xff;
  return out;
}

/** Per-round shift amounts. */
const S = [
  7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5,
  9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11,
  16, 23, 4, 11, 16, 23, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15,
  21,
];

/** The sines table: floor(abs(sin(i + 1)) * 2^32). */
const K = Array.from(
  { length: 64 },
  (_, i) => Math.floor(Math.abs(Math.sin(i + 1)) * 0x100000000) | 0,
);
