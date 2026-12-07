# Browsers

A browser cannot open a TCP socket, so PostgreJS reaches PostgreSQL from one through a WebSocket
relay: a small server that accepts a WebSocket and copies its bytes to and from a TCP connection to
the database. The client speaks the ordinary wire protocol over it. Nothing on the database side
changes, and no extension is needed.

```ts
import { Connection } from 'postgrejs';

const db = new Connection({
  host: 'wss://relay.example.com/postgres',
  user: 'alice',
  password: '...',
  database: 'app',
});
await db.connect();
const r = await db.query('select now() as t', { objectRows: true });
await db.close();
```

A `host` that starts with `ws://` or `wss://` is a relay's address, the way a `host` that starts
with `/` is a Unix socket directory. `port` is not used: the relay decides which server the bytes
go to. The address can also come from `PGHOST`, a bare connection string
(`new Connection('wss://...')`), or the `host` parameter of a `postgres://` URL, and it can sit in
a list of hosts beside ordinary ones. It works the same on any runtime with a global `WebSocket`;
CI runs its tests on Node and Bun.

## Installing

`npm install postgrejs` and import it as usual. The package has a `browser` export condition, so a
bundler building for the browser picks `browser/index.js`: a single ES module with every Node
module the driver uses replaced by a browser stand-in (a Buffer and stream polyfill, MD5 in plain
JavaScript, and so on). Nothing needs configuring and nothing else needs installing.

It is 383 kB minified, 114 kB gzipped. Class names are kept, so `Connection` and `DatabaseError`
still read as themselves in a browser console.

Cloudflare's bundler asks for `browser` as well as `workerd`, and the package answers `workerd`
first, so a Worker still gets the build with TCP sockets. A test pins which file each runtime
resolves to.

## What the relay has to do

- Accept a WebSocket and open one TCP connection to PostgreSQL for it.
- Copy bytes both ways unchanged, sending them to the browser as **binary** frames. A text frame
  is treated as a broken relay and closes the connection.
- When the WebSocket closes, send what is still queued for the database before closing the TCP
  side. A cancel request is one frame followed at once by a close, and it often arrives while the
  TCP connection is still being opened; a relay that drops queued bytes loses it.
- Decide the target itself. Never take the database address from the client.

Cancelling a query opens a second, short-lived WebSocket to the same address, just as it opens a
second TCP connection on Node.

This one, on Node with the `ws` package, is what the tests use:

```ts
import net from 'node:net';
import { WebSocketServer } from 'ws';

const wss = new WebSocketServer({ port: 8080 });
wss.on('connection', ws => {
  const tcp = net.connect(5432, '127.0.0.1');
  tcp.on('data', chunk => ws.send(chunk));
  ws.on('message', data => tcp.write(data as Buffer));
  const close = () => {
    tcp.destroy();
    ws.close();
  };
  tcp.on('close', close);
  tcp.on('error', close);
  ws.on('close', () => tcp.end()); // end(), not destroy(): see above
});
```

`postgrejs-gateway`, the Rust proxy in `gateway/`, passes the same tests over `ws://` and over
`wss://` (`pnpm run test:gateway` and `test:gateway:tls`). No other relay has been tested here.

## postgrejs-gateway

`postgrejs-gateway` is the relay this repository builds, a proxy written in Rust in `gateway/`.
Besides relaying, it checks the page's origin, keeps a session for each login that the page's
later connections join, limits connections, and reaches a server that takes no connections from
outside through `postgrejs-agent`. Its documentation:

- [GATEWAY.md](GATEWAY.md): running the proxy, its flags and configuration file, limits, load
  balancers, and TLS to the state database and monitor URLs.
- [GATEWAY-INSTALL.md](GATEWAY-INSTALL.md): the release binaries, `install.sh`, the systemd
  services and the container images.
- [GATEWAY-SESSIONS.md](GATEWAY-SESSIONS.md): sessions and their tokens, on the proxy and in
  postgrejs.
- [GATEWAY-AGENT.md](GATEWAY-AGENT.md): `postgrejs-agent`, token logins on PostgreSQL 18, and the
  agent inside PostgreSQL.
- [GATEWAY-OBSERVABILITY.md](GATEWAY-OBSERVABILITY.md): logs, metrics and health checks.

## Security

**A relay reachable from the internet makes the database reachable from the internet.** Anyone who
can open the WebSocket can try to log in. PostgreSQL's own authentication still applies to every
connection, but the server is now exposed to whoever finds the address. [Limits](GATEWAY.md#limits) on how
fast connections arrive and how many one role holds slow a password guesser down; they do not stop
one.

**A server that trusts the proxy would let anyone in.** If `pg_hba.conf` says `trust` for the
address the proxy connects from, or `trust` or `peer` for the socket an agent uses, as many images
do, every login through the proxy gets in as any role it names, without a password. The proxy watches for this: when the server says `AuthenticationOk` before it
has asked for anything, the login is refused. A test setup whose server trusts everyone, on a
network nobody else reaches, can pass `--allow-passwordless`; the proxy then warns once at
startup. An agent warns at startup when its server lets the monitor URL's role in without a
password.

**Credentials in a browser belong to whoever runs the browser.** A password compiled into a page
is visible to every visitor. This fits when each user signs in with their own PostgreSQL role and
the database's grants and row-level security decide what they may see. It does not fit a shared
application role. For that, keep the queries on a server. An application that already signs its
users in can give the page an
[access token](GATEWAY-SESSIONS.md#logging-in-with-an-access-token) in place of a password; the
token names a role of its own, and whoever holds it can use it until it expires or is revoked.

**Encryption is the WebSocket's.** Use a `wss://` address. TLS between the client and PostgreSQL
is not negotiated over the relay, so `ssl`, `requireSSL` and `sslNegotiation: 'direct'` are
refused with a relay address, and SCRAM runs without channel binding. Another client that sends
an `SSLRequest` through `postgrejs-gateway` gets `N` from the proxy itself, as from a server
without TLS, and goes on unencrypted inside the WebSocket. The leg from the relay to the database
is the relay's to protect.

## Authentication

SCRAM runs on WebCrypto (`crypto.subtle`), which browsers offer only in a secure context: a page
served over `https:`, or from `localhost`. MD5 uses the JavaScript implementation the browser build
carries, since WebCrypto has no MD5. Both are checked in CI, where the browser build logs in
through a relay with each method on PostgreSQL 12, 16 and 18. Through a `postgrejs-agent` the
proxy relays SCRAM only and refuses a server that asks for MD5 or a cleartext password, so roles
behind an agent need a SCRAM password ([GATEWAY-AGENT.md](GATEWAY-AGENT.md)).

## What has been checked

The browser build, loaded as a page in Chrome 156 and connected through the relay above to
PostgreSQL 18:

- connecting, and closing again
- binary parameters and results: `int4`, `numeric`, `bytea`, `timestamptz`, `int4[]`
- a cursor fetched in batches
- a server error, then the connection used again
- cancelling a running query (SQLSTATE 57014)
- a `Pool` running queries in parallel
- a connection to an ordinary host refused, with a message that says to use a `wss://` one

On every push, CI also runs the full set of WebSocket tests on Node and Bun through the same kind
of relay: the extended protocol, prepared statements, cursors, `LISTEN`/`NOTIFY`, cancelling and
pooling. It builds the browser bundle, checks that it imports nothing, and connects with it.
The whole suite also runs through the proxy alone, over TLS, through `postgrejs-agent`, with
token logins through the validator module, and through the extension's worker with its own
validator.

## What is not available

- **TLS options** (`ssl`, `requireSSL`, `sslNegotiation`): refused, see above.
- **Unix domain sockets**: a browser has no filesystem to put one on.
- **An ordinary host**: a TCP connection is refused with an error that says to use a `ws://` or
  `wss://` address.
