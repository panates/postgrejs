/* node:net in the browser build. A browser cannot open a TCP socket, so
   the only way out is a ws:// or wss:// host, and this says so at the one
   place a TCP socket would have been made. */

export class Socket {
  constructor() {
    throw new Error(
      'A browser cannot open a TCP connection to PostgreSQL. Set host to the ' +
        'ws:// or wss:// address of a WebSocket relay, e.g. ' +
        "new Connection({ host: 'wss://relay.example.com', ... })",
    );
  }
}

/** Only reached on the TLS path, which a browser never takes. */
export function isIP(input: string): number {
  if (/^\d{1,3}(\.\d{1,3}){3}$/.test(input)) return 4;
  return input.includes(':') ? 6 : 0;
}

export default { Socket, isIP };
