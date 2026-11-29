import { md5 } from '../md5.js';

/* node:crypto in the browser build. The driver reaches for it in two
   places only: MD5 password authentication, which needs createHash('md5'),
   and the certificate hash for channel binding, which needs a TLS socket a
   browser never has. SCRAM itself runs on WebCrypto everywhere. */

class Md5Hash {
  private readonly _chunks: Uint8Array[] = [];

  update(data: string | Uint8Array, encoding?: string): this {
    this._chunks.push(
      typeof data === 'string'
        ? Buffer.from(data, (encoding || 'utf8') as BufferEncoding)
        : data,
    );
    return this;
  }

  digest(): Buffer;
  digest(encoding: 'hex'): string;
  digest(encoding?: 'hex'): Buffer | string {
    const digest = Buffer.from(md5(Buffer.concat(this._chunks)));
    return encoding === 'hex' ? digest.toString('hex') : digest;
  }
}

export function createHash(algorithm: string): Md5Hash {
  if (algorithm.toLowerCase() !== 'md5')
    throw new Error(
      `crypto.createHash('${algorithm}') is not available in the browser build`,
    );
  return new Md5Hash();
}

export default { createHash };
