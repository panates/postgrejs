/* node:tls in the browser build. Encryption is the WebSocket's (wss://);
   the driver refuses ssl options together with webSocket before it would
   get here. TLSSocket must still be a class, because the driver tests
   sockets with instanceof. */

export class TLSSocket {}

export function connect(): never {
  throw new Error(
    'TLS to PostgreSQL is not available in a browser; use a wss:// address for webSocket',
  );
}

export default { TLSSocket, connect };
