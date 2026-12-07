import { type ChildProcess, execFileSync, spawn } from 'node:child_process';
import { chmodSync, mkdtempSync, writeFileSync } from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import readline from 'node:readline';
import { Client } from 'pg';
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
  /**
   * The access token the WebSocket tests log in with, under
   * `test:gateway:access`; undefined otherwise.
   */
  accessToken?: string;
  close(): Promise<void>;
}

/**
 * Starts a WebSocket relay on a free local port, in front of the server the
 * rest of the suite uses.
 *
 * With `PGGATEWAY_BIN` set to a built `postgrejs-gateway`, that
 * binary is the relay, so the WebSocket tests run through the real proxy.
 * With `PGGATEWAY_TLS_CERT` and `PGGATEWAY_TLS_KEY` as well,
 * it serves `wss://` with that certificate, which the test process must
 * trust (`NODE_EXTRA_CA_CERTS`); `support/test-gateway.mjs --tls` sets all of
 * it up. With `PGAGENT_BIN` as well, the proxy has no upstream and a built
 * `postgrejs-agent` relays every session to the server through its tunnel
 * (`support/test-gateway.mjs --agent`). With `PGAGENT_EXTENSION` instead,
 * the agent is the background worker of the `postgrejs_agent` extension,
 * which the server must preload: the relay points it at the proxy with
 * `ALTER SYSTEM` and sets its settings back on close
 * (`support/test-gateway.mjs --extension`). With `PGGATEWAY_ACCESS_TOKENS`
 * as well, the relay creates the plain role {@link ACCESS_ROLE} and gives
 * the proxy an access token for it, which the WebSocket tests log in with
 * (`support/test-gateway.mjs --access`).
 * Without it, the relay is the simplest kind there is, in Node: one TCP
 * connection to PostgreSQL per WebSocket, bytes copied both ways unchanged.
 */
export async function startWsRelay(): Promise<WsRelay> {
  /* 127.0.0.1 rather than localhost, which Node resolves to ::1 first: CI's
     pg_hba.conf lets the MD5 and SCRAM test users in over IPv4 only. */
  const host = process.env.PGHOST || '127.0.0.1';
  const port = process.env.PGPORT ? parseInt(process.env.PGPORT, 10) : 5432;
  const gateway = process.env.PGGATEWAY_BIN;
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
  const agentBin = process.env.PGAGENT_BIN;
  const extension = !!process.env.PGAGENT_EXTENSION;
  /* The test servers trust local connections (`POSTGRES_HOST_AUTH_METHOD:
     trust`), which the proxy refuses by default. */
  const args = ['--listen', '127.0.0.1:0', '--allow-passwordless'];
  let key = '';
  let keyFile = '';
  if (agentBin || extension) {
    // `agent-key` prints the key, then the line of the key file that admits it.
    const [newKey, line] = execFileSync(bin, ['agent-key', '*'], {
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'ignore'],
    })
      .trim()
      .split('\n');
    key = newKey;
    const dir = mkdtempSync(path.join(os.tmpdir(), 'postgrejs-agent-'));
    const keys = path.join(dir, 'keys');
    writeFileSync(keys, line + '\n', { mode: 0o600 });
    if (extension) {
      /* The worker runs as the server's OS user, which must be able to read
         the agent's key file. */
      chmodSync(dir, 0o755);
      keyFile = path.join(dir, 'agent.key');
      writeFileSync(keyFile, key + '\n', { mode: 0o644 });
    }
    args.push(
      '--agents-listen',
      '127.0.0.1:0',
      '--registration-keys-file',
      keys,
    );
  } else args.push('--upstream', `${host}:${port}`);
  let accessToken: string | undefined;
  if (process.env.PGGATEWAY_ACCESS_TOKENS) {
    accessToken = await accessTokenFile(bin, host, port, args);
  }
  const { PGGATEWAY_TLS_CERT: cert, PGGATEWAY_TLS_KEY: tlsKey } = process.env;
  if (cert && tlsKey) args.push('--tls-cert', cert, '--tls-key', tlsKey);
  const child = spawn(bin, args, { stdio: ['ignore', 'pipe', 'pipe'] });
  let agent: ChildProcess | undefined;
  let worker: Client | undefined;
  const exited = (proc: ChildProcess) =>
    new Promise<void>(resolve => {
      if (proc.exitCode !== null || proc.signalCode !== null) resolve();
      else proc.once('exit', () => resolve());
    });
  const stop = async (proc: ChildProcess) => {
    if (proc.exitCode === null && proc.signalCode === null)
      proc.kill('SIGTERM');
    await exited(proc);
  };
  const relay: WsRelay = {
    url: '',
    sessions: 0,
    gateway: true,
    log: [],
    accessToken,
    close: async () => {
      if (agent) await stop(agent);
      if (worker)
        await configureWorker(worker, {}).finally(() => worker!.end());
      await stop(child);
    },
  };
  let registered: () => void = () => undefined;
  const registration = new Promise<void>(resolve => (registered = resolve));
  readline.createInterface({ input: child.stderr! }).on('line', line => {
    if (/^connection \d+ opened/.test(line)) relay.sessions++;
    else {
      if (line.startsWith('connection ')) relay.log.push(line);
      if (/^agent .* registered /.test(line)) registered();
      if (process.env.PGGATEWAY_LOG) console.error(line);
    }
  });
  /* Every line is queued as it comes: readline emits a line whether or not
     anyone listens, and both of the proxy's lines can arrive at once. */
  const lines: string[] = [];
  const waiting: ((line: string) => void)[] = [];
  readline.createInterface({ input: child.stdout! }).on('line', line => {
    const waiter = waiting.shift();
    if (waiter) waiter(line);
    else lines.push(line);
  });
  const ended = new Promise<never>((_, reject) => {
    child.once('error', reject);
    child.once('exit', code =>
      reject(new Error(`postgrejs-gateway exited with code ${code}`)),
    );
  });
  ended.catch(() => undefined);
  const nextLine = () =>
    Promise.race([
      lines.length
        ? Promise.resolve(lines.shift()!)
        : new Promise<string>(resolve => waiting.push(resolve)),
      ended,
    ]);
  const listening = /^listening on (wss?:\/\/\S+)$/.exec(await nextLine());
  if (!listening) throw new Error('Unexpected postgrejs-gateway output');
  relay.url = listening[1];
  if (extension) {
    const agents = /^agents listening on (ws:\/\/\S+)$/.exec(await nextLine());
    if (!agents) throw new Error('Unexpected postgrejs-gateway output');
    worker = new Client({ host, port, database: 'postgres' });
    await worker.connect();
    const route = process.env.PGGATEWAY_TEST_TOKEN_ROUTE;
    await configureWorker(worker, {
      gateway: agents[1],
      key_file: keyFile,
      databases: '*',
      // Over TCP, as the binary agent relays, so that pg_hba.conf asks the
      // MD5 and SCRAM test users for their passwords.
      backend_address: `${host}:${port}`,
      ...(route
        ? { [route.startsWith('/') ? 'token_socket' : 'token_address']: route }
        : {}),
    });
    /* The worker that runs with other settings exits and is started again
       five seconds later. */
    let timer: NodeJS.Timeout | undefined;
    await Promise.race([
      registration,
      new Promise<never>((_, reject) => {
        timer = setTimeout(
          () =>
            reject(
              new Error(
                'The postgrejs_agent worker did not register: is the library in shared_preload_libraries?',
              ),
            ),
          20_000,
        );
      }),
    ]).finally(() => clearTimeout(timer));
  } else if (agentBin) {
    const agents = /^agents listening on (ws:\/\/\S+)$/.exec(await nextLine());
    if (!agents) throw new Error('Unexpected postgrejs-gateway output');
    const user = encodeURIComponent(process.env.PGUSER || 'postgres');
    const password = process.env.PGPASSWORD
      ? ':' + encodeURIComponent(process.env.PGPASSWORD)
      : '';
    const database = encodeURIComponent(process.env.PGDATABASE || 'postgres');
    agent = spawn(
      agentBin,
      [
        '--gateway',
        agents[1],
        '--backend-address',
        `${host}:${port}`,
        '--database',
        '*',
      ],
      {
        stdio: ['ignore', 'ignore', 'pipe'],
        env: {
          ...process.env,
          // Kept out of the command line, where any user could read them.
          PGAGENT_KEY: key,
          PGAGENT_MONITOR_URL: `postgres://${user}${password}@${host}:${port}/${database}`,
        },
      },
    );
    readline.createInterface({ input: agent.stderr! }).on('line', line => {
      if (process.env.PGGATEWAY_LOG) console.error(line);
    });
    const failed = new Promise<never>((_, reject) =>
      agent!.once('exit', code =>
        reject(new Error(`postgrejs-agent exited with code ${code}`)),
      ),
    );
    // Once registered, the agent exits only when close() stops it.
    failed.catch(() => undefined);
    await Promise.race([registration, failed]);
  }
  return relay;
}

/**
 * The role the WebSocket tests log in as with an access token. An access
 * token never logs in as a superuser, so it is not the suite's own role.
 */
export const ACCESS_ROLE = 'postgrejs_test_access';

/**
 * Creates {@link ACCESS_ROLE} when it is missing, makes an access token for
 * it with the gateway's `access-token`, and adds the file that holds it to
 * the gateway's `args`.
 *
 * @returns The access token.
 */
async function accessTokenFile(
  bin: string,
  host: string,
  port: number,
  args: string[],
): Promise<string> {
  const admin = new Client({ host, port });
  await admin.connect();
  try {
    await admin.query(
      `do $$ begin
         if not exists (select from pg_roles where rolname = '${ACCESS_ROLE}') then
           create role ${ACCESS_ROLE} login;
         end if;
       end $$`,
    );
  } finally {
    await admin.end();
  }
  // `access-token` prints the token, then its line for the access token file.
  const [token, line] = execFileSync(bin, ['access-token', ACCESS_ROLE, '*'], {
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'ignore'],
  })
    .trim()
    .split('\n');
  const dir = mkdtempSync(path.join(os.tmpdir(), 'postgrejs-access-'));
  const file = path.join(dir, 'access.tokens');
  writeFileSync(file, line + '\n', { mode: 0o600 });
  args.push('--access-tokens-file', file);
  return token;
}

/** The extension's settings the relay sets, by their names after `postgrejs_agent.`. */
const workerSettings = [
  'gateway',
  'key_file',
  'databases',
  'backend_address',
  'token_socket',
  'token_address',
];

/**
 * Sets the extension's settings to `values`, resets the others, and has the
 * server read its configuration again.
 */
async function configureWorker(
  client: Client,
  values: Record<string, string>,
): Promise<void> {
  for (const name of workerSettings) {
    const value = values[name];
    await client.query(
      value === undefined
        ? `alter system reset postgrejs_agent.${name}`
        : `alter system set postgrejs_agent.${name} = '${value.replace(/'/g, "''")}'`,
    );
  }
  await client.query('select pg_reload_conf()');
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
