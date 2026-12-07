/**
 * SCRAM-SHA-256, and the channel binding that ties it to the TLS
 * connection underneath.
 */
/* The arithmetic runs on WebCrypto (`globalThis.crypto`), not node:crypto,
   so the same code authenticates in a browser, where there is no
   node:crypto. Node has had WebCrypto as a global since 19 and this
   package requires 22. Measured on Node 24 at PostgreSQL's default 4096
   iterations: PBKDF2 takes 0.31 ms through pbkdf2Sync and 0.32 ms through
   subtle.deriveBits, with byte-identical output. What it costs is that
   WebCrypto is asynchronous, so continueSession() returns a promise; the
   test vector in test/A-common/sasl.spec.ts is RFC 7677's. */
export namespace SASL {
  const CLIENT_KEY = 'Client Key';
  const SERVER_KEY = 'Server Key';
  /**
   * The GS2 header states what the client can do about channel binding, and
   * the server checks it against what it offered. `n` means the client does
   * not support it; `y` means it does but saw no -PLUS mechanism offered -
   * which is what lets the server notice an attacker having stripped it;
   * `p=...` means it is in use.
   */
  const GS2_NONE = 'n,,';
  const GS2_SUPPORTED_UNUSED = 'y,,';
  const GS2_BOUND = 'p=tls-server-end-point,,';

  /** One exchange in progress: what was sent, and what is needed to check the reply. */
  export interface Session {
    username: string;
    mechanism: string;
    nonce: string;
    clientFirstMessage: string;
    clientFinalMessage: string;
    serverSignature: string;
    /** The GS2 header this session announced; repeated in the final message. */
    gs2Header: string;
    /** tls-server-end-point data, present only for SCRAM-SHA-256-PLUS. */
    bindingData?: Buffer;
  }

  /**
   * @param bindingData - the server certificate's hash, for
   *   SCRAM-SHA-256-PLUS. Pass undefined for the plain mechanism, and
   *   `supportsBinding` to say whether the client could have done it, which
   *   is what tells the server a stripped -PLUS offer would be an attack.
   */
  export function createSession(
    username: string,
    mechanism: string,
    bindingData?: Buffer,
    supportsBinding?: boolean,
  ): Session {
    const nonce = Buffer.from(
      globalThis.crypto.getRandomValues(new Uint8Array(18)),
    ).toString('base64');
    const gs2Header = bindingData
      ? GS2_BOUND
      : supportsBinding
        ? GS2_SUPPORTED_UNUSED
        : GS2_NONE;
    const clientFirstMessage = `${gs2Header}${firstMessageBare(username, nonce)}`;
    return {
      username,
      mechanism,
      nonce,
      gs2Header,
      bindingData,
      clientFirstMessage,
    } as Session;
  }

  /**
   * Answers the server's first SCRAM message.
   *
   * @param session - The session started for this connection.
   * @param password - The password to prove knowledge of.
   * @param serverData - The server's message.
   * @param channelBinding - The binding data, when the mechanism uses it.
   */
  export async function continueSession(
    session: Session,
    password: string,
    data: string,
  ): Promise<void> {
    const s = data.toString();
    const items = s.split(',');
    let nonce = '';
    let salt = '';
    let iteration = 0;
    for (const i of items) {
      switch (i[0]) {
        case 'r':
          nonce = i.substring(2);
          break;
        case 's':
          salt = i.substring(2);
          break;
        case 'i':
          iteration = parseInt(i.substring(2), 10);
          break;
        default:
          break;
      }
    }
    if (!nonce)
      throw new Error('SASL: SCRAM-SERVER-FIRST-MESSAGE: nonce missing');
    if (!salt)
      throw new Error('SASL: SCRAM-SERVER-FIRST-MESSAGE: salt missing');
    if (!iteration)
      throw new Error('SASL: SCRAM-SERVER-FIRST-MESSAGE: iteration missing');

    if (!nonce.startsWith(session.nonce))
      throw new Error('SASL: Server nonce does not start with client nonce');

    const serverFirstMessage = `r=${nonce},s=${salt},i=${iteration}`;
    // c= carries the header again, with the binding data appended when the
    // channel is bound - so an attacker who relayed the exchange over a
    // different TLS connection produces a different proof.
    const cbind = session.bindingData
      ? Buffer.concat([
          Buffer.from(session.gs2Header, 'utf8'),
          session.bindingData,
        ]).toString('base64')
      : encode64(session.gs2Header);
    const clientFinalMessageWithoutProof = `c=${cbind},r=${nonce}`;
    const authMessage = `${firstMessageBare(
      session.username,
      session.nonce,
    )},${serverFirstMessage},${clientFinalMessageWithoutProof}`;

    const saltPass = await hi(password, salt, iteration);
    const clientKey = await hmac(saltPass, CLIENT_KEY);
    const storedKey = await hash(clientKey);
    const clientSignature = await hmac(storedKey, authMessage);
    const clientProofBytes = xor(clientKey, clientSignature);
    const clientProof = clientProofBytes.toString('base64');

    // Computed here rather than when the server's final message arrives,
    // so finalizeSession() stays a synchronous comparison.
    const serverKey = await hmac(saltPass, SERVER_KEY);
    const serverSignatureBytes = await hmac(serverKey, authMessage);
    session.serverSignature = serverSignatureBytes.toString('base64');
    session.clientFinalMessage =
      clientFinalMessageWithoutProof + ',p=' + clientProof;
  }

  /**
   * Checks the server's final message, which is what proves the server
   * knew the password too.
   *
   * @param session - The session in progress.
   * @param data - The server's final message.
   * @throws Error When the signature does not match, meaning the server
   * is not the one it claims to be.
   */
  export function finalizeSession(session: Session, data: string) {
    let serverSignature = '';

    const arr = data.split(',');
    for (const s of arr) {
      if (s[0] === 'v') serverSignature = s.substring(2);
    }

    if (serverSignature !== session.serverSignature)
      throw new Error('SASL: Server signature does not match');
  }

  const firstMessageBare = function (username: string, nonce: string): string {
    return `n=${username},r=${nonce}`;
  };

  const subtle = () => globalThis.crypto.subtle;
  const utf8 = (str: string) => new TextEncoder().encode(str);

  /**
   * Hi() is, essentially, PBKDF2 [RFC2898] with HMAC() as the
   * pseudorandom function (PRF) and with dkLen == output length of
   * HMAC() == output length of H()
   */
  const hi = async function (
    text: string,
    salt: string,
    iterations: number,
  ): Promise<Buffer> {
    const key = await subtle().importKey('raw', utf8(text), 'PBKDF2', false, [
      'deriveBits',
    ]);
    const bits = await subtle().deriveBits(
      {
        name: 'PBKDF2',
        hash: 'SHA-256',
        salt: new Uint8Array(Buffer.from(salt, 'base64')),
        iterations,
      },
      key,
      256,
    );
    return Buffer.from(bits);
  };

  const encode64 = (str: string) => Buffer.from(str).toString('base64');

  const hmac = async function (key: Buffer, msg: string): Promise<Buffer> {
    const k = await subtle().importKey(
      'raw',
      new Uint8Array(key),
      { name: 'HMAC', hash: 'SHA-256' },
      false,
      ['sign'],
    );
    return Buffer.from(await subtle().sign('HMAC', k, utf8(msg)));
  };

  const hash = async function (data: Buffer): Promise<Buffer> {
    return Buffer.from(await subtle().digest('SHA-256', new Uint8Array(data)));
  };

  const xor = function (a: any, b: any): Buffer {
    a = Buffer.isBuffer(a) ? a : Buffer.from(a);
    b = Buffer.isBuffer(b) ? b : Buffer.from(b);
    if (a.length !== b.length)
      throw new Error('Buffers must be of the same length');
    const l = a.length;
    const out = Buffer.allocUnsafe(l);
    for (let i = 0; i < l; i++) {
      out[i] = a[i] ^ b[i];
    }
    return out;
  };
}
