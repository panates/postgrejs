/**
 * Runs the test suite with the WebSocket tests going through the Rust proxy,
 * `postgrejs-gateway`, instead of the Node relay. Builds the proxy first.
 *
 * With `--agent` the proxy has no upstream: `postgrejs-agent` dials its
 * agents' listener and relays every session to the server, so the suite runs
 * through proxy, tunnel and agent.
 *
 * With `--token`, which implies `--agent`, the agent takes token logins too:
 * a connection that joins a session reaches PostgreSQL 18 through the token
 * route and the validator module, without its password. The route is
 * `PGGATEWAY_TEST_TOKEN_ROUTE` (`host:port`, or a socket directory) and the
 * module's socket `PGGATEWAY_TEST_VALIDATOR_SOCKET`, with
 * `PGGATEWAY_TEST_VALIDATOR_UID` and `PGGATEWAY_TEST_VALIDATOR_GROUP` when the
 * server runs as another user: the same variables the Rust tests read. The
 * proxy then logs at `debug`, which is where it says a login used its token,
 * and the WebSocket tests check that every login that joined a session did.
 *
 * With `--access`, which implies `--token`, the WebSocket tests log in with
 * an access token the proxy made, for a plain role the relay creates, and
 * never with a password: the token's first login reaches the server through
 * the token route as well.
 *
 * With `--extension` the agent is the `postgrejs_agent` background worker
 * inside the server, which must preload the library and be on this machine:
 * the suite points it at the proxy with `ALTER SYSTEM`, as a superuser, and
 * sets its settings back at the end. It takes token logins as `--token` does,
 * through `PGGATEWAY_TEST_TOKEN_ROUTE` and the extension's own validator, so
 * no validator socket is involved.
 *
 * With `--tls` the proxy serves `wss://` with a self-signed certificate for
 * 127.0.0.1, made here with the `openssl` command, and the suite runs with
 * that certificate in `NODE_EXTRA_CA_CERTS`. Node reads that variable only at
 * startup, which is why this is a script and not something the relay can set
 * up for itself. Any other arguments go to mocha.
 *
 *   node support/test-gateway.mjs [--tls] [--agent | --token | --access | --extension] [mocha arguments...]
 */
import { spawnSync } from 'node:child_process';
import { mkdirSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const target = path.join(root, 'gateway', 'target');
const args = process.argv.slice(2);
const tls = args.includes('--tls');
const extension = args.includes('--extension');
const access = args.includes('--access');
const token = access || args.includes('--token');
const agent = token || args.includes('--agent');
const mochaArgs = args.filter(
  a => !['--tls', '--agent', '--token', '--access', '--extension'].includes(a),
);
const exe = process.platform === 'win32' ? '.exe' : '';

/** Runs a command in the repository root and exits with its code if it fails. */
function run(command, commandArgs, env = process.env) {
  const result = spawnSync(command, commandArgs, {
    cwd: root,
    env,
    stdio: 'inherit',
    shell: process.platform === 'win32',
  });
  if (result.error) throw result.error;
  if (result.status !== 0) process.exit(result.status ?? 1);
}

run('cargo', [
  'build',
  '--manifest-path',
  path.join('gateway', 'Cargo.toml'),
  '--locked',
]);

const env = {
  ...process.env,
  PGGATEWAY_BIN: path.join(target, 'debug', `postgrejs-gateway${exe}`),
};
if (agent)
  env.PGAGENT_BIN = path.join(target, 'debug', `postgrejs-agent${exe}`);

if (extension) {
  if (!process.env.PGGATEWAY_TEST_TOKEN_ROUTE) {
    console.error('--extension needs PGGATEWAY_TEST_TOKEN_ROUTE');
    process.exit(1);
  }
  // The relay reads the route itself and hands it to the worker.
  env.PGAGENT_EXTENSION = '1';
} else if (token) {
  const {
    PGGATEWAY_TEST_TOKEN_ROUTE: route,
    PGGATEWAY_TEST_VALIDATOR_SOCKET: socket,
    PGGATEWAY_TEST_VALIDATOR_UID: uid,
    PGGATEWAY_TEST_VALIDATOR_GROUP: group,
  } = process.env;
  if (!route || !socket) {
    console.error(
      '--token needs PGGATEWAY_TEST_TOKEN_ROUTE and PGGATEWAY_TEST_VALIDATOR_SOCKET',
    );
    process.exit(1);
  }
  // The agent is started by the suite, with this environment.
  env[
    route.startsWith('/')
      ? 'PGAGENT_BACKEND_TOKEN_SOCKET'
      : 'PGAGENT_BACKEND_TOKEN_ADDRESS'
  ] = route;
  env.PGAGENT_VALIDATOR_SOCKET = socket;
  if (uid) env.PGAGENT_VALIDATOR_UID = uid;
  if (group) env.PGAGENT_VALIDATOR_GROUP = group;
}

if (access) env.PGGATEWAY_ACCESS_TOKENS = '1';

if (token || extension) {
  env.PGGATEWAY_LOG_LEVEL = 'debug';
  env.PGGATEWAY_TOKEN_LOGINS = '1';
  /* The token route is usually ::1, which pg_hba.conf can tell apart from
     127.0.0.1. The suite's own connections to localhost must not take it, and
     Node tries ::1 first unless told otherwise. */
  env.NODE_OPTIONS = [process.env.NODE_OPTIONS, '--dns-result-order=ipv4first']
    .filter(Boolean)
    .join(' ');
}

if (tls) {
  const dir = path.join(target, 'test-tls');
  mkdirSync(dir, { recursive: true });
  const cert = path.join(dir, 'cert.pem');
  const key = path.join(dir, 'key.pem');
  run('openssl', [
    'req',
    '-x509',
    '-newkey',
    'ec',
    '-pkeyopt',
    'ec_paramgen_curve:prime256v1',
    '-nodes',
    '-days',
    '1',
    '-subj',
    '/CN=127.0.0.1',
    '-addext',
    'subjectAltName=IP:127.0.0.1',
    '-keyout',
    key,
    '-out',
    cert,
  ]);
  Object.assign(env, {
    NODE_EXTRA_CA_CERTS: cert,
    PGGATEWAY_TLS_CERT: cert,
    PGGATEWAY_TLS_KEY: key,
  });
}

run('mocha', mochaArgs, env);
