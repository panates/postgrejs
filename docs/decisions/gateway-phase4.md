# Gateway phase 4: the agent and the tunnel

Status: decided on 2026-12-05, not built yet. This page fills in the "Agent" and "Several proxies
from the start" sections of [gateway.md](gateway.md) for phase 4. As in
[gateway-phase3.md](gateway-phase3.md), each section describes the problem first, then what was
chosen and why. The list at the end records the decisions themselves.

## What phase 4 delivers, and what it does not

Phase 4 adds `postgrejs-agent`, a second binary that runs next to the database. It dials out to
the proxies, tells them which databases it serves, and relays the sessions they send it to the
local PostgreSQL. The database then needs no port open to the proxies, only outbound access to
them. The proxy learns to relay a login either to an `[[upstream]]`, as it does today, or through
an agent's tunnel.

Everything the proxy already does stays as it is and applies to agent mode unchanged: the
`Origin` check, sessions and tokens, revocation, the log. The browser does not know which mode a
proxy runs in.

Left for later phases: the PostgreSQL 18 `oauth` validator (phase 5), the agent as a pgrx
extension (phase 6), and choosing a replica for read-only sessions (below).

## The shape of a tunnel

```
agent ──wss──> proxy :9443        one tunnel per proxy, opened by the agent
  stream 0     control: registration, heartbeats, the list of proxies, locked roles
  stream n     one per browser connection: the PostgreSQL bytes, unchanged
```

**Transport: a WebSocket over TLS.** The agent connects to the proxy's agent listener the way a
browser connects to its client listener. It shares the TLS and WebSocket code the proxy already
has, and, unlike a protocol of its own on a raw TLS port, it passes through networks that let only
HTTPS out, and later through an HTTP `CONNECT` proxy. The agent listener is a port of its own
(`[agents] listen`, already reserved in the configuration file), so it can have its own firewall
rules and its own certificate, and a browser can never reach it.

**Multiplexing: yamux inside the WebSocket.** Every browser connection becomes a stream inside the
agent's tunnel. Streams need flow control: without it one browser that reads slowly fills the
tunnel's buffers and stalls every other session on it. yamux (the `tokio-yamux` crate; see "Built
so far" for why not libp2p's `yamux`) has per-stream windows, is a fixed and documented format, and is what the agent and the proxy both
need without writing it again. The alternatives:

- Framing of our own (stream id, type, length) is a page of code until flow control, which is
  where such protocols get their bugs.
- A TCP connection per session, with the agent keeping a few spare ones open to each proxy, needs
  no multiplexing at all: the operating system does the flow control. It costs a handshake and a
  TLS setup whenever the spares run out, about one round trip more per login under load, and many
  more connections through firewalls that count them. gateway.md chose a multiplexed tunnel, and
  this page keeps that choice. The user chose yamux on 2026-12-05.

Stream 0 carries the control messages, as length-prefixed JSON. They are rare and small, and JSON
keeps them readable in a packet capture and easy to extend. The PostgreSQL bytes in the other
streams are never wrapped.

## Registering an agent

The agent's first message on stream 0 is a `hello`:

```json
{
  "v": 1,
  "agent": "db-1.internal/4711",
  "databases": [
    { "name": "shop", "server_version": "18.1", "role": "primary" },
    { "name": "accounting", "server_version": "18.1", "role": "primary" }
  ]
}
```

The proxy answers with the protocol version it will speak, the list of proxies (below), or an
error that closes the tunnel. `v` is the version field gateway.md asked for: a proxy speaks every
version from the oldest it still supports to its own and picks the highest both sides know, so a
proxy upgraded before its agents keeps them working.

The agent learns its databases from its own connection to the local server, the same kind of
connection the role monitor uses: `pg_database` for the names (those it is configured to serve, or
all that allow connections with `databases = ["*"]`), `version()`, and `pg_is_in_recovery()` for
primary or replica. It checks again every minute and sends an `update` when anything changed, which
is how a failover reaches the proxies.

## The registration key

A tunnel is authenticated twice. The agent checks the proxy's certificate like any TLS client,
against the system's roots or a `ca_file`. The proxy checks the agent's registration key, sent in
the WebSocket handshake as `Authorization: Bearer <key>`, which an agent can set where a browser
cannot.

The key has to be bound to the databases it may register. An agent that registers `accounting`
receives every login to `accounting`. SCRAM still keeps the password from it, but it could accept
the login itself and read whatever the application then sends. So a key that one team gets for
its own database must not let it register another team's.

Proposed: the proxy reads its keys from `registration_keys_file`, one per line, each the SHA-256
of a key followed by the databases it admits:

```
# sha256 of the key                                                databases
3f0c9a...e1  shop accounting
9b2d41...07  *
```

The proxy keeps only hashes, so the file leaks no key. `postgrejs-gateway agent-key shop` prints a
new random key and the line to add. A key is revoked by deleting its line, and a `SIGHUP` reload
closes the tunnels that used it. Every proxy needs the same file, which the deployment that already
gives them the same configuration file can do.

The alternative is a table in the state database, which every proxy already reads, so a key added
once works everywhere and needs no reload. It would also make keys plain SQL, like revoking a
session. It does not work for a single proxy without a state database, so the file comes first;
a table can be added later without changing the agent.

## Several proxies

gateway.md has the agent resolve the gateway's name to every address and keep a tunnel to each.
That holds only where DNS lists every proxy, as a Kubernetes headless service does. Behind a load
balancer the name resolves to one address, and the agent would reach one proxy at random. A browser
sent to another proxy would find no agent there. gateway.md lists this as still open.

Proposed: the proxies tell the agent about each other. Each proxy with a state database records the
address agents can reach it at (`[agents] advertise = "10.0.1.7:9443"`) in a new table,
`gateway.proxies`, refreshes it on the upkeep round that already keeps its key alive, and deletes
it when it stops; a row not refreshed for two rounds belongs to a proxy that died. The `hello`
answer and a later `proxies` message carry the current list. The agent keeps one tunnel to every
address on it, which it reaches through the first, load-balanced, name and then directly. Without a
state database there is only one proxy, and the name is enough.

A proxy that is shutting down sends `goaway` on every tunnel. The agent stops expecting new streams
there and lets the open ones finish, and the proxy stops routing new logins to it.

## Routing a login through an agent

A login to `shop` goes to an agent that registered `shop` as a primary. With several such agents,
for two agents on one host for redundancy, the proxy picks the one with the fewest open streams.
With no agent for it, the login goes to an `[[upstream]]` that takes `shop`, and with neither it
gets `3D000`, as today. The configuration design already said a proxy with both routes to the
agent first, and the user confirmed it on 2026-12-05.

Replicas are registered but not used in phase 4. Choosing one needs the client to say it wants a
read-only session, and the `StartupMessage` has no standard parameter for it: libpq's
`target_session_attrs` is decided on the client and never sent. That waits for a design of its own.

On the agent, a new stream is a new connection to the local server, over the Unix socket in
`[backend] socket` or TCP to `[backend] address`. Its first bytes are the browser's first message,
and from then on the agent copies bytes both ways, as the proxy does. A cancel request is a stream
of its own like any other. The proxy routes it by the backend key it saw at login, as the
`[[upstream]]` path already does, and sends a cancel it has no record of to every agent.

## A connection the server lets in without a password

An agent on the database host connects over the Unix socket, and `pg_hba.conf` often trusts local
connections: `local all all trust` in many images, or `peer`. Relayed through the agent, a login
from the internet would then be let in as any role without a password. TCP to `127.0.0.1` has the
same risk under `host all all 127.0.0.1/32 trust`.

Proposed: the proxy refuses any login the server accepts without asking for a password, in every
mode. It sees this in the stream it already splits: an `AuthenticationOk` that no other
authentication request came before. It sends the client the `ErrorResponse` PostgreSQL sends for a
failed login (`28000`) instead, closes the server connection, and logs why. An operator who really
wants it, on a network nobody else reaches, sets `allow_passwordless = true`. The agent checks the
same thing when it starts: it logs in the way a relayed login arrives, as the role of its monitor
URL but without the password, and warns if the server lets it in.

## Roles locked in PostgreSQL

In classic mode the proxy reads `pg_roles` through `monitor_url`. In agent mode the agent already
holds a connection to the server, so it runs the same query for the roles the proxies ask about and
sends `locked` with the roles that can no longer log in; each proxy ends their sessions as the
monitor does now. The proxy then needs no URL, and no password, for a database it cannot reach.

## Liveness

Each side sends a ping on the control stream every 15 seconds and treats a tunnel silent for 45 as dead. A dead
tunnel ends its streams: the browser gets close code 1011, and a client with a `reconnect` hook
connects again, through another tunnel if one is up. The agent reconnects with exponential backoff
from one second to one minute, with jitter, so a restarted proxy is not hit by every agent at once.

## Configuration

The proxy's `[agents]` section, reserved in [gateway-config.md](gateway-config.md):

```toml
[agents]
listen = "0.0.0.0:9443"
advertise = "10.0.1.7:9443"          # with a state database and several proxies
registration_keys_file = "/run/secrets/gateway-agent-keys"
allow_passwordless = false           # applies to [[upstream]] logins as well

[agents.tls]
cert = "/etc/postgrejs-gateway/tunnel-cert.pem"
key = "/etc/postgrejs-gateway/tunnel-key.pem"
```

The agent reads a file of the same kind, with the same rules: flags over `PGAGENT_*` variables over
the file, strict keys, `version = 1`, `_file` twins for secrets, `--check`, `--print-config`, a
reload on `SIGHUP`, and the same log format.

```toml
version = 1
gateway = "wss://gateway.example.com:9443"
key_file = "/run/secrets/agent-key"
# ca_file = "/etc/postgrejs-agent/ca.pem"

[backend]
socket = "/var/run/postgresql"       # or address = "127.0.0.1:5432"
databases = ["shop", "accounting"]   # or ["*"]
monitor_url_file = "/run/secrets/agent-monitor-url"

[log]
format = "text"
level = "info"

[metrics]
listen = "127.0.0.1:9091"            # /metrics, /healthz, /readyz; none by default
```

## Order of work

Each step is one commit after the user approves it, as in phase 3.

1. `crates/protocol`: the control messages, the version negotiation and the registration-key file,
   with unit tests. No networking.
2. The proxy's agent listener: the key check, the registry of agents by database, and routing a
   login through a tunnel stream. The relay works over anything that reads and writes, so a stream
   and a TCP connection go through the same code. Tested against a fake agent in the Rust tests.
3. `postgrejs-agent`: dialling, registering, relaying to the local server, reconnecting, its
   configuration file. Tested against the proxy and the real PostgreSQL in CI, and with
   `pnpm run test:gateway:agent`, which runs the driver's whole suite through proxy and agent.
4. Several proxies: `advertise`, `gateway.proxies`, `goaway`.
5. The passwordless-login refusal, failover updates and locked roles from the agent.
6. The release: the agent in the binaries job, `docs/BROWSER.md` for agent mode, and gateway.md.

## Built so far

Step 1 is `gateway/crates/protocol`. It settled four details the design above left open. The
`hello` names the oldest version the agent speaks as `min_v` beside `v`, and leaves it out when the
agent speaks only one; the proxy cannot pick the highest shared version without both ends of the
agent's range. A message of a type a side does not know is read and ignored, like an unknown
field, so a later version can add messages without breaking older agents. A key is `pgak_`
followed by 32 random bytes in base64url, so one pasted into a log or a repository can be found by
its prefix. The `*` in a key's line stands alone, never next to named databases, because a line
with both would be read two ways.

Step 2 is the proxy's side of the tunnel: `crates/core/src/agents.rs` and `tunnel.rs`, and the
`[agents]` section, the `--agents-*` flags and `postgrejs-gateway agent-key` in the binary. What it
settled:

- **The yamux crate** is `tokio-yamux`, not libp2p's `yamux`. It runs on tokio's own I/O traits,
  its `Control` opens a stream from any task without a lock around the session, and it has no
  `unsafe`. libp2p's crate is built on `futures` I/O and would need an adapter on every stream.
  yamux's own keepalive is off; the `ping` on the control stream is the one heartbeat.
  The published crate (0.3.21) still let one unread stream stall its whole session: it stopped
  reading the connection while a stream's queue of 8 frames was full. The workspace builds a
  patched copy, `gateway/vendor/tokio-yamux` (added 2026-12-07), whose `PATCHED.md` explains the
  fix and when the copy can go.
- **"Stream 0"** above means the first stream the agent opens. yamux keeps id 0 for the session
  itself and numbers the client's streams from 1, so the proxy takes whichever stream arrives first
  as the control stream, and every stream after it is one it opened for a login.
- **The handshake's answers:** a request that is not a WebSocket upgrade gets 426, one without the
  `postgrejs.tunnel` subprotocol 400, and one whose key is not in the file 401, all before yamux
  starts. A key that is in the file but does not admit a database in the `hello` is refused inside
  the tunnel, with the database named, since only the `hello` says which databases the agent has.
- **A refusal is delivered before the tunnel closes.** The proxy sends `refused`, closes the
  control stream and gives yamux a second to flush it; aborting at once lost the message.
- **Reloading the key file** on `SIGHUP` closes, with a `refused`, every agent whose key is gone or
  no longer admits all its databases. A file with errors leaves the keys as they were.
- **A proxy needs no `[[upstream]]`** when it has an agents' listener. A login for a database no
  agent serves then gets `3D000`, like one no upstream takes.
- **`agent-key`** prints the key and then its file line on standard output, and what each one is
  for on standard error, so a script can read the two lines without the explanations. The key goes
  to the agent, the line to the proxy's file; the key never belongs in that file, which would
  refuse it as a line that is not a hash.

Step 3 is `postgrejs-agent`, in `gateway/crates/agent`: a library that dials, registers and
relays, and a binary around it, so the tests can run an agent in the same process as a proxy.
What it settled:

- **Settings.** The file is the one under "Configuration" above. The flags and variables are
  `--gateway`, `--key-file`, `--ca-file`, `--backend-socket`, `--backend-address`, `--database`
  (repeated, or `*`), `--monitor-url`, `--log-format` and `--log-level`, each with its
  `PGAGENT_*` variable. The key itself has no flag, which would show it in the process list: it
  comes from `PGAGENT_KEY` or `key_file`, and must start with `pgak_`. The helpers both binaries
  need for secrets (masking a URL's password, `_file` twins, files other users can read) moved to
  `core::secret`.
- **When the databases are read.** Before every dial, through the monitor URL. A reconnect after
  a failover therefore registers the new role. The check every minute, and the `update` it
  sends, came with step 5. A database named in the settings that the server does not have, or that
  does not allow connections, is left out of the `hello` with a warning.
- **The socket.** `socket` names PostgreSQL's socket directory, for port 5432, or the socket
  file itself. There is no separate port setting.
- **A server that cannot be reached** gets the client the `ErrorResponse` PostgreSQL sends when
  it cannot take a connection, `08006`, rather than a closed stream.
- **Dialling again.** The wait starts at one second, doubles to a minute, and is drawn between
  half the wait and all of it. A tunnel that got as far as a `welcome` resets it, so an agent
  dropped by a restarted proxy comes back within a second or two.
- **The handshake.** The agent checks that the answer names the `postgrejs.tunnel` subprotocol,
  which tells a proxy's browser listener, given by mistake, from its agents' listener. A 401 is
  reported as the proxy not knowing the key. A `ws://` gateway that is not a loopback address
  is warned about at startup.
- **Reload.** `SIGHUP` takes a new key for the next tunnel and a new log level. Everything else
  is logged as needing a restart.
- **Testing.** `pnpm run test:gateway:agent` runs the driver's whole suite through a proxy with no
  upstream and an agent registered for every database, and CI runs it after the TLS run.

Step 4 lets an agent serve several proxies: `[agents] advertise`, the `gateway.proxies` table in
`crates/core/src/peers.rs` and `state.rs`, and the `goaway`. What it settled:

- **`advertise` is a `host:port`,** not a URL. The agent connects to that address but checks the
  certificate against the host name in its own `gateway` setting, and sends that name as the
  `Host`. The proxies behind one load balancer therefore share one certificate, made for the
  name, and need none for their own addresses. `advertise` needs a state database and an agents'
  listener; without one of them the proxy refuses to start. A proxy with both but no `advertise`
  warns at startup that its agents will reach it only through the name.
- **The `welcome` carries the proxy's own address** in a new optional `address` field, so the
  agent knows which proxy the load balancer gave it and does not dial that one again directly.
  An older agent ignores the field, so the protocol version stays 1.
- **The state database's schema is version 2.** It adds `gateway.proxies (address, proxy,
  seen_at)`. A proxy brings a version 1 database up step by step when it starts. A proxy from
  before this step refuses a version 2 database, so every proxy sharing one database has to be
  upgraded together.
- **A round of its own.** The table is refreshed and read every 15 seconds, not on the session
  upkeep round the design named: that round's length follows `sessions.idle`, and the list of
  proxies should not change speed with it. A row not refreshed for two and a half rounds is
  deleted, so a proxy one round late is not yet taken for a stopped one.
- **The agent's tunnels.** The first tunnel goes to the `gateway` name. Every address on the list
  the proxies send, except the one the first tunnel reached, gets a tunnel of its own, dialled
  directly with the same backoff. An address that leaves the list loses its tunnel. If the first
  tunnel is lost, the next one through the name may reach another proxy, and the direct tunnels
  follow the new list.
- **Stopping.** On `SIGTERM` or `SIGINT` a proxy stops refreshing its row, sends `goaway` on every
  tunnel, routes no new login to an agent, deletes its row and, when it has agents, waits half a
  second for the message to arrive before it closes. The agent logs the `goaway` and keeps the
  tunnel until the proxy closes it; its end is then reported as the proxy shutting down.

Step 5 is the refusal of passwordless logins, failovers through `update`, and the role checks
through the agent. What it settled:

- **How the proxy tells.** After a `StartupMessage` it holds the server's answer back until the
  first authentication message or `ErrorResponse` has arrived, passing over a
  `NegotiateProtocolVersion`. If that message is `AuthenticationOk`, the client gets none of the
  server's bytes, only `28000` with "login refused for role", and the log names the server and
  the reason. Any other answer goes to the client as it came. `wire::first_authentication` reads
  the bytes; it has no socket, so its unit test covers every cut.
- **Where the setting lives.** The file has it under `[agents]`, as the design shows, but it is
  a setting of the whole proxy: it needs no agents' listener and applies to `[[upstream]]` logins
  too. The flag is `--allow-passwordless`, the variable `PGGATEWAY_ALLOW_PASSWORDLESS`. Changing
  it needs a restart, and a proxy that allows it warns once at startup. The test setups set it,
  since their servers trust every connection.
- **The agent's own check** runs once, when the agent starts. It connects through `[backend]`,
  as a relayed login does, sends a `StartupMessage` for the monitor URL's role and database, and
  warns (`passwordless_server`) if the server lets it in. It does not refuse to start: whether
  such logins may go on is the proxy's setting.
- **Failover.** Each tunnel reads the databases again every minute, one reading at a time, and
  sends `update` only when the list differs: a primary turned replica, a database created or
  dropped. The proxy routes logins only to primaries, so a demoted server gets no new ones. A
  reading that fails is logged and leaves the list as it was.
- **Role checks.** Every `monitor.interval`, which a reload can change, the proxy sends each agent
  `check_roles` with the roles of its own sessions on that agent's databases, and nothing when
  there are none. The agent connects through the monitor URL, runs the monitor's `pg_roles`
  query and answers `locked` when any role cannot log in. The proxy then ends those roles'
  sessions on that agent's databases. Two agents that serve one database are both asked.

Step 6 is the release. The release workflow's binaries job builds `postgrejs-agent` beside
`postgrejs-gateway` for the same five targets. Its Unix-only parts (the socket, `SIGHUP`, file
permissions) each have a fallback on Windows that nothing else compiles, and a break the release
found would come after npm had published. So the test workflow gained a job that builds both
binaries on `windows-latest`, the runner the release uses. On Windows the agent reaches its server
over TCP only. The agent's test of locked roles logs in as a role of its own, which CI's
`pg_hba.conf` admits over the socket only, so CI gives it `PGGATEWAY_TEST_SOCKET`.
`docs/BROWSER.md` explains how to run the agent, and gateway.md marks the phase done.

## Decided

The user accepted every proposal on this page on 2026-12-05:

1. **Multiplexing:** yamux streams inside one WebSocket per proxy, not a connection per session.
2. **Registration keys:** a file of SHA-256 hashes on every proxy, each bound to the databases it
   may register. A table in the state database may come later.
3. **Finding the other proxies:** each proxy with a state database advertises its tunnel address
   in `gateway.proxies` and passes the list to its agents. Without a state database, the name.
4. **Passwordless logins:** refused in every mode, `[[upstream]]` included, unless
   `allow_passwordless = true`.
5. **An agent and an `[[upstream]]` for the same database:** the agent first.
6. **The agent's variables:** `PGAGENT_*`.
