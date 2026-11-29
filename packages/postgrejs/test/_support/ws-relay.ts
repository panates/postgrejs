import net from 'node:net';
import { WebSocketServer } from 'ws';

/** A running relay: where to point `webSocket`, and how to stop it. */
export interface WsRelay {
  url: string;
  /** Sessions the relay has carried so far. */
  sessions: number;
  close(): Promise<void>;
}

/**
 * Starts a WebSocket relay of the simplest possible kind on a free local
 * port: one TCP connection to PostgreSQL per WebSocket, bytes copied both
 * ways unchanged. It is what the `webSocket` option expects at the other
 * end, and the server it reaches is the one the rest of the suite uses.
 */
export async function startWsRelay(): Promise<WsRelay> {
  const host = process.env.PGHOST || 'localhost';
  const port = process.env.PGPORT ? parseInt(process.env.PGPORT, 10) : 5432;
  const wss = new WebSocketServer({ host: '127.0.0.1', port: 0 });
  await new Promise<void>(resolve => wss.once('listening', () => resolve()));
  const relay: WsRelay = {
    url: `ws://127.0.0.1:${(wss.address() as net.AddressInfo).port}`,
    sessions: 0,
    close: () =>
      new Promise<void>(resolve => {
        for (const client of wss.clients) client.terminate();
        wss.close(() => resolve());
      }),
  };
  wss.on('connection', ws => {
    relay.sessions++;
    const tcp = net.connect(port, host);
    tcp.on('data', chunk => ws.send(chunk));
    ws.on('message', data => tcp.write(data as Buffer));
    const close = () => {
      tcp.destroy();
      ws.close();
    };
    tcp.on('close', close);
    tcp.on('error', close);
    ws.on('close', () => tcp.destroy());
  });
  return relay;
}
