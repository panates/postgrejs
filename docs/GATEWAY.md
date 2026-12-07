# postgrejs-gateway

`postgrejs-gateway` is the WebSocket proxy in `gateway/` that postgrejs in a browser connects
through. [BROWSER.md](BROWSER.md) covers the client side, and `docs/decisions/gateway.md` why the
proxy is built the way it is. It relays the wire protocol unchanged and adds what a relay on the
internet needs: an origin check, sessions, limits, and agents for servers it cannot reach.

This page covers running the proxy: its flags and configuration file, limits, load balancers, and
TLS to the state database and monitor URLs. The rest of its documentation:

- [GATEWAY-INSTALL.md](GATEWAY-INSTALL.md): the release binaries, `install.sh` and the systemd
  services, `install.ps1` and the Windows services, and the container images.
- [GATEWAY-SESSIONS.md](GATEWAY-SESSIONS.md): sessions and their tokens, on the proxy and in
  postgrejs, and logging in with an access token instead of a password.
- [GATEWAY-AGENT.md](GATEWAY-AGENT.md): `postgrejs-agent`, token logins on PostgreSQL 18, and the
  agent inside PostgreSQL.
- [GATEWAY-OBSERVABILITY.md](GATEWAY-OBSERVABILITY.md): logs, metrics and health checks.

## Running it

Each gateway release, tagged `gateway-v1.0.0` and on, attaches the binaries to its GitHub Release;
[GATEWAY-INSTALL.md](GATEWAY-INSTALL.md) installs them. To build one yourself, run `cargo build --release` in `gateway/`.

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
- `--listen` defaults to `127.0.0.1:8080`. The proxy connects to PostgreSQL only once the
  client's first message has arrived, so a WebSocket that sends nothing never reaches the database.
- `--log-format` and `--log-level` set how the proxy logs; see
  [Logs](GATEWAY-OBSERVABILITY.md#logs).
- `--allow-passwordless` lets a login go on when the server lets it in without asking for a
  password. By default the proxy refuses such a login: the client gets the error a failed login
  gets (`28000`), and the log says why. See [Security](BROWSER.md#security).
- `--connections`, `--connections-per-address`, `--connections-per-role`,
  `--handshakes-per-second` and `--handshakes-per-second-per-address` set [limits](#limits).
  Open connections are capped at 10000 in all and 256 from one address by default; the others
  have no limit unless set.
- `--access-tokens-file` names the file of the access tokens the proxy made, which a login can
  present in place of a password ([GATEWAY-SESSIONS.md](GATEWAY-SESSIONS.md#logging-in-with-an-access-token)).
  `postgrejs-gateway access-token` makes a token and its line.
- `--token-lifetime`, `--token-renewal`, `--session-idle` and `--session-lifetime` set how long
  sessions and their tokens live ([GATEWAY-SESSIONS.md](GATEWAY-SESSIONS.md)). They take a number with `s`, `m` or `h`, and default to
  `10m`, `6m`, `30m` and `12h`.
- Every option can also come from an environment variable: `PGGATEWAY_` and the flag's
  name in capitals with underscores, such as `PGGATEWAY_UPSTREAM` or
  `PGGATEWAY_STATE_URL`. `PGGATEWAY_ALLOW_ORIGIN` takes a comma-separated list. A
  flag wins over its variable. A URL with a password belongs in a variable or in the configuration
  file, since any user of the machine can read a process's command line; `--help` lists the
  variables but never shows the value of the two URL ones.

## The configuration file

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

[access]
tokens_file = "/etc/postgrejs-gateway/access.tokens"

[[access.oidc]]
issuer = "https://login.example.com/realms/shop"
audience = "postgrejs"
role_claim = "pg_role"
roles = ["shop_*"]
databases = ["shop"]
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
  certificates (read from their files again), the registration keys, the access token file, the
  monitor interval and the log level. It logs any other change as needing a restart and leaves it alone. A file that no
  longer parses changes nothing. Windows has no `SIGHUP`: there the Windows service reloads on
  `sc.exe control postgrejs-gateway paramchange`, and a proxy run at a prompt gets a renewed
  certificate in through the certificate check above.

## Limits

```toml
[limits]
connections = 10000
connections_per_address = 256
connections_per_role = 20
handshakes_per_second = 200
handshakes_per_second_per_address = 20
```

- `connections` is how many connections the proxy holds open in all, and `connections_per_address`
  how many from one client address. They default to 10000 and 256. A connection holds its place from
  the moment it is accepted until it closes, so a socket that connects and sends nothing counts too,
  for the 30 seconds the proxy waits for its request, and a client that went away without closing
  its connection, for the minute and a half TCP keepalive takes to notice. One more is dropped as
  soon as it is accepted, and the log says so (`connections_limited`) once for each run of dropped
  connections. Without a cap one host could open sockets until the proxy had no file descriptor
  left, and then nobody could connect. A relayed connection takes two descriptors, so keep
  `connections` well under half the proxy's descriptor limit; the systemd unit sets
  `LimitNOFILE=65536`. Raise `connections_per_address` when many clients share one address the proxy
  cannot see past, such as a NAT gateway or a balancer that is not trusted to name the client.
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
  stay open, even over a lowered cap.

## Behind a load balancer

```toml
[listen]
trusted_proxies = ["10.0.0.0/8"]
proxy_protocol = true
```

`trusted_proxies` (`--trusted-proxy`) names the balancers whose word on the client's address the
proxy takes, as addresses or networks. The log and the limits per address then use the client's
address. A peer not on the list is the client, whatever it sends.

- With `proxy_protocol` (`--proxy-protocol`), every connection from such a balancer must start with
  a PROXY protocol header, version 1 or 2, which HAProxy (`send-proxy-v2`), nginx
  (`proxy_protocol on`) and AWS's network load balancers send. It comes before TLS, so the limits
  still act before the handshake. A connection from the balancer without the header is dropped. A
  header without an address, such as a balancer's own health check, leaves the balancer's.
- Without it, the handshake's `X-Forwarded-For` names the client: the rightmost address in it that
  is not a trusted balancer, since a client can write anything to the left of what its balancer
  adds. This suits a balancer that ends TLS itself and talks `ws://` to the proxy. Its connections
  count against the limits in all when they arrive, and against the client's own once the request
  is read; a client over its rate or its cap gets `429`.
- `SIGHUP` applies a change to either from the next connection on.

## TLS to the state database and monitor URLs

The proxy's connections to its state database and to every monitor URL
([GATEWAY-SESSIONS.md](GATEWAY-SESSIONS.md)) take TLS from the URL's `sslmode`,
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
