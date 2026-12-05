import { spawn } from 'node:child_process';
import net from 'node:net';
import readline from 'node:readline';
import { WebSocketServer } from 'ws';

/** A running relay: the address to use as host, and how to stop it. */
export interface WsRelay {
  url: string;
  /** Sessions the relay has carried so far. */
  sessions: number;
  /** Whether it is `postgrejs-gateway`, which has sessions and tokens. */
  gateway: boolean;
  /** The gateway's lines about connections, other than their opening. */
  log: string[];
  close(): Promise<void>;
}

/**
 * Starts a WebSocket relay on a free local port, in front of the server the
 * rest of the suite uses.
 *
 * With `POSTGREJS_GATEWAY_BIN` set to a built `postgrejs-gateway`, that
 * binary is the relay, so the WebSocket tests run through the real proxy.
 * With `POSTGREJS_GATEWAY_TLS_CERT` and `POSTGREJS_GATEWAY_TLS_KEY` as well,
 * it serves `wss://` with that certificate, which the test process must
 * trust (`NODE_EXTRA_CA_CERTS`); `support/test-gateway.mjs --tls` sets all of
 * it up.
 * Without it, the relay is the simplest kind there is, in Node: one TCP
 * connection to PostgreSQL per WebSocket, bytes copied both ways unchanged.
 */
export async function startWsRelay(): Promise<WsRelay> {
  /* 127.0.0.1 rather than localhost, which Node resolves to ::1 first: CI's
     pg_hba.conf lets the MD5 and SCRAM test users in over IPv4 only. */
  const host = process.env.PGHOST || '127.0.0.1';
  const port = process.env.PGPORT ? parseInt(process.env.PGPORT, 10) : 5432;
  const gateway = process.env.POSTGREJS_GATEWAY_BIN;
  return gateway
    ? startGateway(gateway, host, port)
    : startNodeRelay(host, port);
}

/**
 * Runs the `postgrejs-gateway` binary at `bin`, listening on a free port. It
 * prints its address to standard output, and a line for each connection it
 * opens to standard error, which is how `sessions` is counted.
 */
async function startGateway(
  bin: string,
  host: string,
  port: number,
): Promise<WsRelay> {
  const args = ['--listen', '127.0.0.1:0', '--upstream', `${host}:${port}`];
  const { POSTGREJS_GATEWAY_TLS_CERT: cert, POSTGREJS_GATEWAY_TLS_KEY: key } =
    process.env;
  if (cert && key) args.push('--tls-cert', cert, '--tls-key', key);
  const child = spawn(bin, args, { stdio: ['ignore', 'pipe', 'pipe'] });
  const exited = new Promise<void>(resolve =>
    child.once('exit', () => resolve()),
  );
  const relay: WsRelay = {
    url: '',
    sessions: 0,
    gateway: true,
    log: [],
    close: async () => {
      if (child.exitCode === null && child.signalCode === null)
        child.kill('SIGTERM');
      await exited;
    },
  };
  readline.createInterface({ input: child.stderr! }).on('line', line => {
    if (/^connection \d+ opened/.test(line)) relay.sessions++;
    else {
      if (line.startsWith('connection ')) relay.log.push(line);
      if (process.env.POSTGREJS_GATEWAY_LOG) console.error(line);
    }
  });
  relay.url = await new Promise<string>((resolve, reject) => {
    child.once('error', reject);
    child.once('exit', code =>
      reject(new Error(`postgrejs-gateway exited with code ${code}`)),
    );
    readline.createInterface({ input: child.stdout! }).once('line', line => {
      const m = /^listening on (wss?:\/\/\S+)$/.exec(line);
      if (m) resolve(m[1]);
      else reject(new Error(`Unexpected postgrejs-gateway output: ${line}`));
    });
  });
  return relay;
}

async function startNodeRelay(host: string, port: number): Promise<WsRelay> {
  const wss = new WebSocketServer({ host: '127.0.0.1', port: 0 });
  const upstreams = new Set<net.Socket>();
  await new Promise<void>(resolve => wss.once('listening', () => resolve()));
  const relay: WsRelay = {
    url: `ws://127.0.0.1:${(wss.address() as net.AddressInfo).port}`,
    sessions: 0,
    gateway: false,
    log: [],
    close: () =>
      new Promise<void>(resolve => {
        for (const client of wss.clients) client.terminate();
        for (const tcp of upstreams) tcp.destroy();
        wss.close(() => resolve());
      }),
  };
  wss.on('connection', ws => {
    relay.sessions++;
    const tcp = net.connect(port, host);
    upstreams.add(tcp);
    tcp.on('data', chunk => ws.send(chunk));
    ws.on('message', data => tcp.write(data as Buffer));
    const close = () => {
      tcp.destroy();
      ws.close();
    };
    tcp.on('close', () => {
      upstreams.delete(tcp);
      close();
    });
    tcp.on('error', close);
    /* end(), not destroy(): a cancel request is one frame followed at once
       by a close, and it often arrives while the TCP connection is still
       being opened. destroy() would drop the bytes still queued for it, and
       the server would never see the request. */
    ws.on('close', () => tcp.end());
  });
  return relay;
}
