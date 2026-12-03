/**
 * Runs the test suite with the WebSocket tests going through the Rust proxy,
 * `postgrejs-gateway`, instead of the Node relay. Builds the proxy first.
 *
 * With `--tls` the proxy serves `wss://` with a self-signed certificate for
 * 127.0.0.1, made here with the `openssl` command, and the suite runs with
 * that certificate in `NODE_EXTRA_CA_CERTS`. Node reads that variable only at
 * startup, which is why this is a script and not something the relay can set
 * up for itself. Any other arguments go to mocha.
 *
 *   node support/test-gateway.mjs [--tls] [mocha arguments...]
 */
import { spawnSync } from 'node:child_process';
import { mkdirSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const target = path.join(root, 'gateway', 'target');
const args = process.argv.slice(2);
const tls = args.includes('--tls');
const mochaArgs = args.filter(a => a !== '--tls');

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
  POSTGREJS_GATEWAY_BIN: path.join(
    target,
    'debug',
    process.platform === 'win32'
      ? 'postgrejs-gateway.exe'
      : 'postgrejs-gateway',
  ),
};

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
    POSTGREJS_GATEWAY_TLS_CERT: cert,
    POSTGREJS_GATEWAY_TLS_KEY: key,
  });
}

run('mocha', mochaArgs, env);
