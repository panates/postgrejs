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

The proxy this repository is building (see `docs/decisions/gateway.md`). Releases after 3.17.1
attach a binary of it to the GitHub Release for each platform: Linux (static, x86_64 and arm64),
macOS (Apple silicon) and Windows, with a `SHA256SUMS`, and pushes [container images](#container-images) of
it and the agent. [`install.sh`](#installing-the-proxy-and-the-agent) installs the binaries and the
systemd services. 3.17.1 and earlier have none. To build one yourself, run
`cargo build --release` in `gateway/`.

```bash
postgrejs-gateway --listen 0.0.0.0:8443 --upstream 10.0.0.5:5432 \
  --tls-cert cert.pem --tls-key key.pem --allow-origin https://app.example.com
```

- `--upstream` is the PostgreSQL server connections go to. The client cannot choose another. With
  several servers, the configuration file below sends each login to the one that takes its
  database.
- `--tls-cert` and `--tls-key` turn on `wss://`. They take PEM files: the certificate chain with
  the proxy's own certificate first, and the private key. Without them the proxy serves plain
  `ws://`, and it warns when that address is not a loopback one. The proxy reads both files again
  every `--certificate-check-interval` (`1m` by default), and serves a renewed pair from the next
  connection on, so certbot or cert-manager can replace them in place with no restart and no
  signal. A certificate that does not go with its key, as when the new certificate is written
  before the new key, is logged, and the pair before stays in use until the files agree. The same
  goes for the agents' listener's certificate.
- `--allow-origin` names a page origin that may connect. Repeat it for each one. A browser always
  sends its page's origin, and a handshake from any other origin gets `403`. Without the flag no
  browser can connect at all. `*` allows every page, which is meant only for development. A client
  that sends no `Origin` header is not a browser and is let through: such a client could send any
  origin it liked, so only PostgreSQL's own authentication can keep it out.
- `--listen` defaults to `127.0.0.1:8080`. The proxy prints the address it listens on, and one line
  for each connection opened and closed. It also logs how each login ended, with the role and the
  database, as `connection 3 logged in as alice to shop, session <id>` or
  `connection 3 login as alice to shop failed`. It connects to PostgreSQL only once the client's
  first message has arrived, so a WebSocket that sends nothing never reaches the database.
- `--log-format json` writes each log line as a JSON object instead, with the event's name and its
  facts as fields (`event`, `connection`, `role`, `database`, `session`) and the sentence in
  `msg`. `--log-level` (`error`, `warn`, `info` or `debug`, default `info`) sets the least severe
  event written.
- `--allow-passwordless` lets a login go on when the server lets it in without asking for a
  password. By default the proxy refuses such a login: the client gets the error a failed login
  gets (`28000`), and the log says why. See "Security" below.
- `--connections-per-role`, `--handshakes-per-second` and `--handshakes-per-second-per-address`
  set [limits](#limits). There are none by default.
- `--token-lifetime`, `--token-renewal`, `--session-idle` and `--session-lifetime` set how long
  sessions and their tokens live (below). They take a number with `s`, `m` or `h`, and default to
  `10m`, `6m`, `30m` and `12h`.
- Every option can also come from an environment variable: `PGGATEWAY_` and the flag's
  name in capitals with underscores, such as `PGGATEWAY_UPSTREAM` or
  `PGGATEWAY_STATE_URL`. `PGGATEWAY_ALLOW_ORIGIN` takes a comma-separated list. A
  flag wins over its variable. A URL with a password belongs in a variable or in the configuration
  file, since any user of the machine can read a process's command line; `--help` lists the
  variables but never shows the value of the two URL ones.

### The configuration file

`--config gateway.toml` (or `PGGATEWAY_CONFIG`) reads the settings from a TOML file. A flag wins
over its variable, a variable over the file, and the file over the default, so an image can ship a
file and a deployment can change one value with a variable. The proxy reads only the file it is
given and searches nowhere else.

```toml
version = 1

[listen]
address = "0.0.0.0:8443"
allow_origins = ["https://app.example.com"]

[listen.tls]
cert = "/etc/postgrejs-gateway/cert.pem"
key = "/etc/postgrejs-gateway/key.pem"

[[upstream]]
database = "accounting"
address = "10.0.0.5:5432"
monitor_url_file = "/run/secrets/monitor-accounting"

[[upstream]]
# No database: every database the other upstreams do not name.
address = "10.0.0.6:5432"

[sessions]
token_lifetime = "10m"
token_renewal = "6m"
idle = "30m"
lifetime = "12h"

[state]
url_file = "/run/secrets/gateway-state-url"

[monitor]
interval = "1m"

[log]
format = "text"
level = "info"
```

Each `[[upstream]]` takes the logins for its `database`; the one without a `database` takes every
other. A login for a database no upstream takes gets the error PostgreSQL sends for one that does
not exist (`3D000`), and the proxy connects nowhere. `--upstream` and `--monitor-url` set the
upstream without a database. A cancel request goes to the server whose backend it names; when the
proxy has no connection to that backend, because it runs on another proxy behind the same address,
the request goes to every upstream, and the server that does not know the key ignores it.

A URL can sit in a file of its own, named by `url_file` or `monitor_url_file`, which is how Docker
and Kubernetes hand out secrets. The proxy refuses a configuration file that holds a password while
other users can read it. A misspelt key is an error, and so is a file without `version = 1`.

- `postgrejs-gateway --config gateway.toml --check` reports every error in the configuration and
  exits without listening.
- `--print-config` prints the configuration in effect, after flags and variables, with every
  password replaced by `***`.
- On `SIGHUP` the proxy reads the file again and applies the origins, the limits, the TLS
  certificates (read from their files again), the registration keys, the monitor interval and the
  log level. It logs any other change as needing a restart and leaves it alone. A file that no
  longer parses changes nothing. Windows has no `SIGHUP`; there the certificate check above is how
  a renewed certificate gets in.

### Limits

```toml
[limits]
connections_per_role = 20
handshakes_per_second = 200
handshakes_per_second_per_address = 20
```

- `connections_per_role` is how many connections one role may hold open on this proxy, logins
  still in progress included. One more gets the error PostgreSQL sends a role with too many
  connections, `53300`, before the proxy connects anywhere. A role is counted on each server apart,
  as PostgreSQL counts it: `alice` on two servers is two roles.
- `handshakes_per_second` is how many new connections a second the proxy accepts in all, and
  `handshakes_per_second_per_address` how many from one client address. Each lets a burst of that
  many through at once. A connection over either is dropped as soon as it is accepted, before its
  TLS handshake, which is the work a flood makes the proxy do; the log says so once for each run
  of dropped connections. Behind a load balancer every client has the balancer's address, unless
  the balancer is trusted to name the client (below).
- Each proxy counts on its own: three proxies with `connections_per_role = 20` let a role hold
  up to 60 connections between them.
- `SIGHUP` applies a change to any of them from the next connection on. Connections already open
  stay open.

### Behind a load balancer

```toml
[listen]
trusted_proxies = ["10.0.0.0/8"]
proxy_protocol = true
```

`trusted_proxies` (`--trusted-proxy`) names the balancers whose word on the client's address the
proxy takes, as addresses or networks. The log and the limit per address then use the client's
address. A peer not on the list is the client, whatever it sends.

- With `proxy_protocol` (`--proxy-protocol`), every connection from such a balancer must start with
  a PROXY protocol header, version 1 or 2, which HAProxy (`send-proxy-v2`), nginx
  (`proxy_protocol on`) and AWS's network load balancers send. It comes before TLS, so the limits
  still act before the handshake. A connection from the balancer without the header is dropped. A
  header without an address, such as a balancer's own health check, leaves the balancer's.
- Without it, the handshake's `X-Forwarded-For` names the client: the rightmost address in it that
  is not a trusted balancer, since a client can write anything to the left of what its balancer
  adds. This suits a balancer that ends TLS itself and talks `ws://` to the proxy. Its connections
  count against the rate in all when they arrive, and against the client's rate once the request
  is read; a client over its rate gets `429`.
- `SIGHUP` applies a change to either from the next connection on.

### Metrics and health checks

```toml
[metrics]
listen = "127.0.0.1:9090"
```

`listen` (`--metrics-listen`) opens a port of its own, over plain HTTP, apart from the one browsers
use. Keep it off the internet: on the loopback address, or on an address only the cluster reaches.
Without it the proxy serves no metrics. It answers three paths:

- `/metrics`, in Prometheus' text format.
- `/healthz` answers `200` whenever the process does. Point the check that restarts a hung proxy at it.
- `/readyz` answers `503` with the reason when the proxy should get no new connections: it has been
  told to stop and is handing its agents over, or its state database does not answer within two
  seconds. A load balancer checks this one.

What the proxy reports:

| Metric | What it counts |
| --- | --- |
| `postgrejs_gateway_connections` | WebSocket connections open now |
| `postgrejs_gateway_relayed_bytes_total{direction}` | Bytes relayed `to_server` and `to_client` |
| `postgrejs_gateway_sessions` | Sessions in this proxy's memory |
| `postgrejs_gateway_agents` | Agents with a tunnel open to this proxy |
| `postgrejs_gateway_handshakes_refused_total{limit}` | Connections dropped by a [rate limit](#limits), `per_address` or `in_all` |
| `postgrejs_gateway_certificate_expiry_timestamp_seconds{listener}` | When the certificate of `relay` and of `agents` expires, in Unix seconds |
| `postgrejs_gateway_events_total{event}` | Every event in the log, by its name in `json` format: `login`, `login_failed`, `role_limited`, `origin_refused`, `token_refused` and the rest |
| `postgrejs_gateway_info{version}` | Always 1; the version is the label |

`postgrejs_gateway_events_total` counts every event, including those the log level leaves out.
An alert on certificates is
`postgrejs_gateway_certificate_expiry_timestamp_seconds - time() < 14 * 86400`. No label holds a
role, a database or a client's address.

The agent binary takes the same option, `--metrics-listen` (`[metrics] listen` in its file,
`PGAGENT_METRICS_LISTEN`). Its `/readyz` answers `200` while a tunnel to at least one proxy is
open. It reports `postgrejs_agent_tunnel_up{gateway}`, 1 or 0 for each proxy it dials,
`postgrejs_agent_connections`, `postgrejs_agent_relayed_bytes_total{direction}` (`to_server`,
`to_proxy`), `postgrejs_agent_events_total{event}` and `postgrejs_agent_info{version}`. The agent
inside PostgreSQL serves none: PostgreSQL itself is what is watched there.

A change to `listen` takes a restart.

### Installing the proxy and the agent

`gateway/install.sh` downloads the binaries of a release for Linux (x86_64 and arm64) or macOS on
Apple silicon, checks each archive against the release's `SHA256SUMS`, and installs them to
`/usr/local/bin`. On Linux, `--systemd` also installs the services:

```bash
curl -fsSL https://raw.githubusercontent.com/panates/postgrejs/main/gateway/install.sh | sudo sh -s -- --systemd
```

- `--version 3.18.0` installs that release instead of the latest.
- `--binary gateway` or `--binary agent` installs one of the two. The default is both.
- `--prefix /opt/postgrejs` installs to `/opt/postgrejs/bin`, and the services run them from
  there.

`--systemd` creates the system user `postgrejs` and `/etc/postgrejs`, owned by root and readable
by the group, and installs `postgrejs-gateway.service` and `postgrejs-agent.service` to
`/etc/systemd/system`. It starts nothing. The services run as `postgrejs`, read
`/etc/postgrejs/gateway.toml` and `/etc/postgrejs/agent.toml`, and restart after a failure.
`systemctl reload` sends `SIGHUP`, which reads the file again (see
[The configuration file](#the-configuration-file)). Write the file, then start the service:

```bash
sudo chown postgrejs: /etc/postgrejs/gateway.toml
```

```bash
sudo chmod 600 /etc/postgrejs/gateway.toml
```

```bash
sudo systemctl enable --now postgrejs-gateway
```

A file that holds a password must belong to `postgrejs` and be mode `0600`: the binaries refuse
one that others can read. The agent's registration key goes in a `key_file` with the same owner
and mode, not in `PGAGENT_KEY`. A reload reads the key file again, but a service's environment
stays as it was at start. The agent's service has `/run/postgrejs-agent` for the validator socket
of [token logins](#token-logins-on-postgresql-18): set `socket =
"/run/postgrejs-agent/validator.sock"` under `[validator]`.

Both services run with a read-only filesystem and no capabilities, except that the proxy may bind
a port below 1024. The proxy's open-file limit is 65536, two for each connection. On Windows,
take the `.zip` from the release page; Intel Macs have no binary, so build one there.

### Container images

Releases after 3.17.1 push `ghcr.io/panates/postgrejs-gateway` and
`ghcr.io/panates/postgrejs-agent` for `linux/amd64` and `linux/arm64`, tagged with the version
(`3.18.0`, without the `v`) and `latest`. Each holds the static binary attached to the same
release, on `gcr.io/distroless/static-debian12:nonroot`: no shell, uid 65532, and the CA bundle
the agent checks a proxy's certificate against. The image's entry point is the binary, so
arguments after the image name are its flags.

```bash
docker run -p 8080:8080 -p 127.0.0.1:9090:9090 ghcr.io/panates/postgrejs-gateway:3.18.0 \
  --upstream db.internal:5432 --allow-origin https://app.example.com
```

The image sets `PGGATEWAY_LISTEN=0.0.0.0:8080` and `PGGATEWAY_METRICS_LISTEN=0.0.0.0:9090`
(the agent's, `PGAGENT_METRICS_LISTEN=0.0.0.0:9091`), because an address of `127.0.0.1` inside a
container cannot be reached from outside it. A variable wins over the configuration file, so
`[listen] address` and `[metrics] listen` in a file have no effect until you override the
variable with `-e` or `env`. Keep the metrics port off the internet: publish it to `127.0.0.1`,
as above, or leave it to the cluster's network.

There is no `HEALTHCHECK`, because the image has no `curl` to run one with. In Kubernetes, point
the probes at the metrics port:

```yaml
livenessProbe:
  httpGet: { path: /healthz, port: 9090 }
readinessProbe:
  httpGet: { path: /readyz, port: 9090 }
```

Put a connection string with a password in a Secret and name the mounted file with `url_file` or
`monitor_url_file`, or pass it as `PGGATEWAY_STATE_URL` from the Secret. The proxy reads such a
file whatever its mode. A configuration file that holds a password itself must not be readable
by the group or by everyone, which a Secret mounted with the default mode `0644` is; keep the
configuration file in a ConfigMap and the passwords out of it.

### Sessions

Every login through the proxy opens a session. Just before the first `ReadyForQuery`, the proxy
hands the client a token for it as a `ParameterStatus` named `postgrejs.gateway_token`. While the
connection is open, a fresh token follows every `--token-renewal`. A login that fails gets no
token.

A client that opens another WebSocket with the subprotocols `postgrejs.v1` and
`postgrejs.token.<token>` joins the same session. It still logs in to PostgreSQL as usual, unless
its agent takes [token logins](#token-logins-on-postgresql-18). The proxy first checks the token, and the role and database of the login against it. A token that is
expired, unknown or for an ended session closes the WebSocket with code `4003`. A token for another
role or database closes it with `1008`. PostgreSQL sees neither.

A client that closes its WebSocket with code `4001` logs out: the proxy ends the whole session and
closes its other connections with `4003`. A session also ends `--session-idle` after its last
connection closes, and `--session-lifetime` after its login, open connections or not.

Without `--state-url` the proxy keeps sessions in its own memory and says so when it starts. Run
one instance then: a second one would not know the first one's sessions, and a restart ends them
all.

With `--state-url postgres://user@host/gateway`, every proxy keeps its sessions and its public key
in that database, so a token from one proxy works on any other. Give the proxies a database of
their own, never the one they relay to; it may sit on the same server. The proxy creates its schema
there at startup, `gateway.sessions` among it. Revoking is plain SQL:
`delete from gateway.sessions where role = 'alice'` closes every connection of alice's sessions on
every proxy.

A role locked in PostgreSQL itself (`NOLOGIN`, past `VALID UNTIL`, or dropped) cannot tell the
proxy. With `--monitor-url postgres://anyrole@host/db`, a connection to the database the proxy
relays to, the proxy reads `pg_roles` every `--monitor-interval` (default `1m`) and ends the
sessions of such a role, closing their connections with `4003`. With several upstreams each has its
own `monitor_url`, and it ends only the sessions of the databases that upstream takes. Any role will do, since `pg_roles`
is readable by all. Without the flag, such a role keeps its open connections until they close or
its sessions are ended. A changed password is not seen either way: reading it takes a superuser.
An application that changes a password and wants the old sessions gone deletes them from the state
database.

The connections to the state database and to every monitor URL take TLS from the URL's `sslmode`,
as libpq does. `disable` never uses it, `prefer`, the default, uses it when the server offers it,
and `require` always does. `require` also checks the server's certificate, and that it names the
URL's host, against the system's certificates or the file `--state-ca-file` or `--monitor-ca-file`
names (`ca_file` under `[state]` and `[monitor]`); libpq checks that much only under
`verify-full`. Under `prefer` the certificate is checked only when such a file is given, so that a
server with a self-signed certificate, which is how Debian and Ubuntu install PostgreSQL, works
without one. Write `sslmode=require` in a URL that crosses a network you do not control.

Over TLS, a SCRAM password login is bound to the certificate the connection saw (SCRAM-SHA-256-PLUS
with `tls-server-end-point`), as libpq does from PostgreSQL 13 on. `channel_binding=require` in the
URL makes the login fail unless it is bound, which stops a man in the middle even where the
certificate is not checked: his certificate hashes differently from the server's. Under the
default, `prefer`, an attacker can still refuse TLS or present a certificate with nothing to bind
to, and the login goes on unbound. A TLS proxy between the gateway and PostgreSQL that opens a
TLS connection of its own to the server breaks binding, as it does for libpq; give such a URL
`channel_binding=disable`.

### Sessions in postgrejs

postgrejs keeps the token and presents it by itself; it does not show up in
`connection.sessionParameters`. A `Connection` keeps its token in memory, and so does a `Pool`,
with one token for all of its connections, so they share one session. A connection that presents a
token the proxy refuses, because the session ended while nothing was connected, forgets it and logs
in again without one.

A reloaded page starts with no token and so opens a new session. To keep the session across a
reload, keep the token somewhere that outlives the page, with `gatewayTokenStore`:

```ts
const db = new Connection({
  host: 'wss://gateway.example.com',
  user: 'alice',
  password,
  gatewayTokenStore: {
    get: () => sessionStorage.getItem('pg-token') ?? undefined,
    set: token =>
      token
        ? sessionStorage.setItem('pg-token', token)
        : sessionStorage.removeItem('pg-token'),
  },
});
```

Any script that runs in the page can then read the token, an injected one included. Whether that
is acceptable is the application's call.

`close({ logout: true })` on a `Connection` or a `Pool` closes with `4001`, so the proxy ends the
session, and forgets the token. The other connections of the session then close with a
`ConnectionLostError` whose `sessionEnded` is `true`; an application can take that as a sign to
show its login screen again.

A connection that drops stays closed unless the configuration has a `reconnect` hook. The hook is
told the attempt number, the error, and whether a transaction was open, and returns a delay in
milliseconds or `false`:

```ts
const db = new Connection({
  host: 'wss://gateway.example.com',
  user: 'alice',
  password,
  reconnect: ({ attempt, inTransaction }) =>
    inTransaction || attempt > 5 ? false : attempt * 1000,
});
db.on('reconnect', ({ attempt }) => {
  // A new PostgreSQL session: temporary tables, prepared statements and
  // SET values are gone. listen() subscriptions were sent again.
});
```

The connection then logs in again with the token, into the same gateway session, and emits
`reconnect`. Queries that were running when the connection dropped have already failed, and an
open transaction is lost; postgrejs never replays either. The hook is not called after `close()`,
for a `connect()` that failed, or when the gateway ended the session. Connections handed out by a
`Pool` do not use it, since the pool replaces a lost one; the pool's `listen()` connection does,
and the pool emits `reconnect` too. The hook works the same with an ordinary TCP host.

### Agents: a server the proxy cannot reach

When nothing may connect to the database from outside, `postgrejs-agent` runs next to it and
connects out to the proxy instead. It keeps one tunnel open, a WebSocket that carries every login
the proxy routes to it, and opens a connection to its server for each. The release attaches it
beside `postgrejs-gateway`. On Windows it reaches its server over TCP only.

On the proxy, `--agents-listen` opens a port of its own for agents, apart from the one browsers
use, and `--agents-tls-cert` with `--agents-tls-key` put it behind TLS. An agent proves itself with
a registration key, and each key may register only the databases it names:

```bash
postgrejs-gateway agent-key shop accounting
```

This prints a key, for the agent, and a line for the file `--registration-keys-file` names, which
holds only the key's hash. `*` instead of database names admits all of them. Deleting a line and
sending the proxy `SIGHUP` closes the tunnels that used that key. A proxy with an agents' listener
needs no `--upstream`.

On the database host:

```bash
PGAGENT_KEY=pgak_... postgrejs-agent --gateway wss://gateway.example.com:9443 \
  --backend-socket /var/run/postgresql --database shop --database accounting \
  --monitor-url postgres://monitor@127.0.0.1/shop
```

- `--gateway` is the proxy's agents' listener. The agent checks its certificate against the
  system's roots, or against `--ca-file`. The agent reads that file again every
  `--certificate-check-interval` (`1m` by default) and on `SIGHUP`, and the next tunnel checks
  against what it holds then. A file that no longer reads is logged, and the certificates read
  before stay.
- The key comes from `PGAGENT_KEY` or from the file `--key-file` names, never from a flag, which
  would show it in the process list.
- `--backend-socket` is PostgreSQL's socket directory, or the socket file. `--backend-address`
  takes `host:port` instead.
- `--database` names a database to serve; repeat it, or give `*` for every one that allows
  connections.
- `--monitor-url` is how the agent reads its server: the databases, the version, whether it is a
  replica, and roles that can no longer log in. Any role will do. It takes TLS as the proxy's URLs
  do, with `--monitor-ca-file` for the certificates to check the server's against.
- `--config` takes a file instead, with the same names, as `postgrejs-agent --print-config` shows.
  Its variables start with `PGAGENT_`.

A login goes to an agent that serves its database as a primary, and only to an `--upstream` when
no agent does. An agent reads its databases again every minute, so after a failover the proxy
stops sending logins to the old primary within a minute. Every `--monitor-interval` the proxy asks
each agent which roles of its sessions can no longer log in and ends their sessions, as the monitor
URL does for an upstream; the proxy needs no URL of its own for an agent's database.

With several proxies, the agent keeps a tunnel to each. They share a `--state-url`, and each one
gives the address agents reach it at directly with `--agents-advertise 10.0.1.7:9443`. The agent
dials the first through its `--gateway` name, which may be a load balancer, learns the others from
it, and dials them directly. All of them must present a certificate for that name. A proxy that
stops tells its agents first, and routes no new login to them.

### Token logins on PostgreSQL 18

A connection that joins a session still answers PostgreSQL's password request, so the page has to
keep the password for every reconnect and every new connection of a `Pool`. On PostgreSQL 18,
behind an agent, it need not: the connection can log in with its token alone, through
PostgreSQL's `oauth` authentication and a validator module that asks the agent.

For each such login the proxy issues a one-time ticket that lives 30 seconds, hands it to the
agent with the login, and presents it to PostgreSQL as the bearer token. The module asks the
agent whether the ticket is good for that role and database, and PostgreSQL lets the login in as
the role it names. The client sees an `AuthenticationOk` where it used to see a SCRAM request.
Nothing in the browser changes, and the first login of a session still uses the password.

`pg_hba.conf` picks a method from how a connection arrives, not from what the client can send, so
token logins need a route of their own. A Unix socket for token logins and TCP for the rest, for
example:

```
# TYPE  DATABASE  USER  ADDRESS        METHOD
local   all       all                  oauth issuer="https://gateway.example.com" scope="postgrejs" validator=postgrejs_gateway delegate_ident_mapping=1
host    all       all   127.0.0.1/32   scram-sha-256
```

PostgreSQL requires `issuer` and `scope` but only shows them to a client whose token it refuses.
`delegate_ident_mapping=1` lets the module's answer stand for the requested role. Anything that
can reach the token route can only present tickets, which are useless without the agent.

The module, `postgrejs_gateway`, is attached to each GitHub Release for PostgreSQL 18 on Linux,
`x86_64` and `aarch64`, with a `.sha256` beside it. Copy `postgrejs_gateway.so` into the server's
`pg_config --pkglibdir`. To build it instead, from `gateway/validator/` in the repository, with
the server's headers and those of OpenSSL and Kerberos installed (`postgresql-server-dev-18`,
`libssl-dev` and `libkrb5-dev` on Debian and Ubuntu):

```bash
make PG_CONFIG=/usr/lib/postgresql/18/bin/pg_config
```

```bash
sudo make install PG_CONFIG=/usr/lib/postgresql/18/bin/pg_config
```

Then load it in `postgresql.conf` and reload the server. Neither setting needs a restart:

```
oauth_validator_libraries = 'postgrejs_gateway'
postgrejs_gateway.agent_socket = '/run/postgrejs-agent/validator.sock'
```

The agent gets the route and the socket the module asks:

```bash
PGAGENT_KEY=pgak_... postgrejs-agent --gateway wss://gateway.example.com:9443 \
  --backend-address 127.0.0.1:5432 --backend-token-socket /var/run/postgresql \
  --validator-socket /run/postgrejs-agent/validator.sock \
  --validator-group 120 --validator-uid 113 \
  --database shop --monitor-url postgres://monitor@127.0.0.1/shop
```

- `--backend-token-socket` is the token route's socket directory, or the socket file.
  `--backend-token-address` takes `host:port` instead.
- `--validator-socket` is where the agent listens for the module. It replaces a socket a stopped
  agent left there, and refuses to start if anything else is in the way.
- Without `--validator-group` only the agent's own user can connect to the socket. When
  PostgreSQL runs as another user, give a group id both users are in, which gives the socket mode
  `0660`, and give PostgreSQL's user id as `--validator-uid`. The agent checks the user behind
  every connection to the socket and answers only its own and that one. Both flags take numbers,
  which `id -g postgres` and `id -u postgres` print.
- In a configuration file these are `token_socket` or `token_address` under `[backend]`, and
  `socket`, `group` and `uid` under `[validator]`.

At startup the agent logs in on the token route as the monitor URL's role and expects PostgreSQL
to ask for a bearer token. It then logs `token logins go through ...` and tells the proxies it
takes token logins. A route that asks for anything else gets a warning, and the agent does
without token logins.

A token login that fails costs the client nothing. Maybe the module is not loaded, or the agent
restarted and lost its tickets. Either way the proxy logs the reason at `warn` and logs in again
through the agent's usual route, where the client answers SCRAM as before. PostgreSQL logs the
module's reason for a refused ticket on its side. A login that got in shows up in
`log_connections`, and `system_user` reads `oauth:postgrejs-gateway:<session>` in it.

With token logins working, postgrejs needs the password only for the first login of a session and
after the session has ended. `password` may be a function, which postgrejs calls only when the
server asks for a password, so an application that would rather not keep the password in memory
can ask the user for it there:

```ts
const db = new Pool({
  host: 'wss://gateway.example.com',
  user: 'alice',
  password: () => askForPassword(),
});
```

### The agent inside PostgreSQL

On PostgreSQL 18 on Linux, the agent can also run inside the server, as a background worker of
the `postgrejs_agent` extension. The postmaster starts it with the server, starts it again five
seconds after it fails, and stops it with the server, so there is no service to install. Token
logins need no socket either: the worker keeps its tickets in shared memory, and the extension's
own validator reads them in the backend that is logging in. The worker runs the same code as
`postgrejs-agent` and the proxy treats it the same way.

It has two costs. The library must be in `shared_preload_libraries`, which takes a restart of the
server, and a managed PostgreSQL service does not let you load it at all. The binary stays the
choice there. Run one or the other for a server, never both.

The extension is attached to each GitHub Release for Linux `x86_64` and `aarch64`, as
`postgrejs_agent-<tag>-pg18-<arch>-linux-gnu.tar.gz` with a `.sha256`. Copy `postgrejs_agent.so`
into the server's `pg_config --pkglibdir`. To build it instead, from `gateway/` in the
repository, with Rust, libclang and the server's headers installed (`libclang-dev`, `clang` and
`postgresql-server-dev-18` on Debian and Ubuntu):

```bash
PGRX_PG_CONFIG_PATH=/usr/lib/postgresql/18/bin/pg_config cargo build --release -p postgrejs-agent-extension
```

The build writes `target/release/libpostgrejs_agent.so`; install it as `postgrejs_agent.so`.

Then, in `postgresql.conf`, followed by a restart:

```
shared_preload_libraries = 'postgrejs_agent'
postgrejs_agent.gateway = 'wss://gateway.example.com:9443'
postgrejs_agent.key_file = '/etc/postgresql/postgrejs-agent.key'
postgrejs_agent.databases = 'shop, accounting'
```

The settings are the agent's flags under other names. Only a superuser can read them, and all of
them except `max_tickets` take effect on a reload:

- `gateway`, `ca_file`, `databases` and `monitor_ca_file` mean what `--gateway`, `--ca-file`,
  `--database` and `--monitor-ca-file` mean. `databases` is a comma-separated list, or `*`.
- `certificate_check_interval` is how often `ca_file` is read to see whether it changed, in
  seconds or with a unit such as `'5min'`, `60s` by default.
- `key_file` is the only way to give the key; the server's OS user must be able to read the file.
  A key is never a setting, because a setting can be read from any superuser session and `ALTER
  SYSTEM` writes it to `postgresql.auto.conf`.
- `backend_socket` defaults to the server's own socket, the first of `unix_socket_directories` at
  the server's port. `backend_address` takes `host:port` instead.
- `monitor_url` defaults to that socket as the server's OS user, to the `postgres` database. That
  works where `peer` maps the OS user to the role of the same name, as on Debian and Ubuntu.
- `token_socket` or `token_address` turns token logins on, as `--backend-token-socket` and
  `--backend-token-address` do.
- `max_tickets` is how many token logins can wait for the validator at once, 1024 by default,
  about 240 kB of shared memory. It is read when the server starts. A ticket that finds the table
  full is dropped, with a warning, and its login falls back to the password.

A reload reads the key file and `ca_file` again, and follows `certificate_check_interval` and
`log_min_messages`, without stopping the agent. A
change to any other setting makes the worker exit, and the postmaster starts it again five seconds later with
the new settings. A reload whose settings have errors changes nothing and logs why. A worker that
starts with errors in its settings waits for a reload that fixes them.

For token logins, the `pg_hba.conf` line names the extension as its validator, and so does
`oauth_validator_libraries`:

```
# TYPE  DATABASE  USER  ADDRESS        METHOD
local   all       all                  oauth issuer="https://gateway.example.com" scope="postgrejs" validator=postgrejs_agent delegate_ident_mapping=1
host    all       all   127.0.0.1/32   scram-sha-256
```

```
oauth_validator_libraries = 'postgrejs_agent'
postgrejs_agent.token_socket = '/var/run/postgresql'
postgrejs_agent.backend_address = '127.0.0.1:5432'
```

The worker logs to the server's log, each line starting with `postgrejs-agent:`. Errors and
warnings come out as `WARNING`, the rest as `LOG`, and its debug lines appear when
`log_min_messages` is `debug1` or lower. The worker is not in `pg_stat_activity`, since it never
connects to a database. It registers with the proxy as `<host>/postgresql-<pid>`, so the proxy's
log names its process. A refused ticket is logged by the backend that refused it, with the role,
the database and the reason.

## Security

**A relay reachable from the internet makes the database reachable from the internet.** Anyone who
can open the WebSocket can try to log in. PostgreSQL's own authentication still applies to every
connection, but the server is now exposed to whoever finds the address. [Limits](#limits) on how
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
application role. For that, keep the queries on a server.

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
through a relay with each method on PostgreSQL 12, 16 and 18.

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
