/**
 * Runs the test suite with the WebSocket tests going through the Rust proxy,
 * `postgrejs-gateway`, instead of the Node relay. Builds the proxy first.
 *
 * With `--agent` the proxy has no upstream: `postgrejs-agent` dials its
 * agents' listener and relays every session to the server, so the suite runs
 * through proxy, tunnel and agent.
 *
 * With `--tls` the proxy serves `wss://` with a self-signed certificate for
 * 127.0.0.1, made here with the `openssl` command, and the suite runs with
 * that certificate in `NODE_EXTRA_CA_CERTS`. Node reads that variable only at
 * startup, which is why this is a script and not something the relay can set
 * up for itself. Any other arguments go to mocha.
 *
 *   node support/test-gateway.mjs [--tls] [--agent] [mocha arguments...]
 */
import { spawnSync } from 'node:child_process';
import { mkdirSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const target = path.join(root, 'gateway', 'target');
const args = process.argv.slice(2);
const tls = args.includes('--tls');
const agent = args.includes('--agent');
const mochaArgs = args.filter(a => a !== '--tls' && a !== '--agent');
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
