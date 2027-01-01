# Gateway: reaching PostgreSQL from a browser

A browser cannot open a TCP socket, so it cannot speak to PostgreSQL. This repository ships the
pieces that let it: postgrejs running in the browser over a WebSocket, a proxy that relays that
WebSocket to PostgreSQL, and an agent that lets the database reach the proxy without opening a
port of its own, as a binary or inside PostgreSQL. This page records what was decided, from
2026-11-28 to the gateway's first release, why, and what was set aside.

The user's guides are on the documentation site: [browsers](https://www.postgrejs.com/docs/guides/browsers) for the browser build
and the relay it connects through, and [the gateway](https://www.postgrejs.com/docs/guides/gateway) for the proxy and the agent.

## What already exists, and what is left to add

Tunnelling the PostgreSQL protocol over a WebSocket is not new. Neon's `@neondatabase/serverless`
runs a shimmed `pg` over a WebSocket to Neon's open-source Go `wsproxy`, which can be self-hosted in
front of any PostgreSQL. `pg-ws` with `db-ws-relay`, `juit-pgproxy` and Xata's gateway do the same
job in other shapes. Every one of them puts a separate proxy process beside the database.

So the claim is not that browsers cannot reach PostgreSQL today. It is these three things:

- **The client.** Neon's driver is `pg` underneath: text protocol for most types and `pg`'s parsing.
  postgrejs speaks the binary protocol for every type, and its benchmarks already measure the
  difference on Node. A browser port keeps that.
- **No inbound port on the database.** The agent dials out to the proxy, so the database can sit on
  a private network, behind NAT, with nothing listening for the internet.
- **Authentication that comes with the product.** The existing projects warn against putting a
  database password in a browser and leave the answer to the user. This design answers it.

## Shape

```
browser (postgrejs) --wss--> proxy --tunnel (opened by the agent)--> agent --unix socket--> backend
browser (postgrejs) --wss--> proxy --TCP--> PostgreSQL                       (classic mode)
```

The WebSocket carries the PostgreSQL wire protocol unchanged, as binary frames. The proxy does not
translate it, so SCRAM, transactions, cursors, `COPY` and `LISTEN/NOTIFY` keep working as they do
over TCP.

The client names the proxy as its host: `host: 'wss://gateway.example.com'`. A host that starts
with `ws://` or `wss://` is what selects the WebSocket socket, the way a host that starts with `/`
selects a Unix socket directory, and `port` is not used.

Classic mode needs no agent: the proxy is given `host:port` and connects itself. It is the mode for
managed databases, which do not let anyone install an agent beside them.

### Set aside: a protocol of our own

A JSON message protocol that the server executes through SPI was considered and dropped. It would
have to rebuild authentication, sessions, transactions and type encoding, and one background worker
is one backend, so concurrency would need a worker per connection and `shm_mq` between them.
Relaying the existing protocol gets all of that from PostgreSQL itself.

### Set aside: the WebSocket server inside PostgreSQL

A background worker that accepts WebSocket connections itself was the first idea. It loses on four
counts:

- It parses untrusted input from the internet inside the database's own process tree, as the
  `postgres` OS user next to the data files. A segfault there makes the postmaster terminate every
  backend and run crash recovery.
- It makes the database host reachable from browsers, which most operators will not accept.
- It needs `shared_preload_libraries`, a superuser and a restart to install or upgrade, and managed
  services refuse it.
- It has to be built for every PostgreSQL major version and platform.

What survives of the idea is the agent below, which keeps the useful half - nothing extra to deploy
and direct access to the database - without the internet-facing parser.

## The agent

The agent opens outbound connections to the proxies and relays sessions from them to local backends
over the Unix socket or TCP. It speaks one authenticated, multiplexed protocol to one kind of peer, the
proxy, and does not touch PostgreSQL's APIs while relaying, so a single-threaded event loop is
enough and PostgreSQL's lack of thread safety does not come into it.

It ships first as a standalone binary: no restart, and it can run in the same network as a managed
database. The same crate also runs inside PostgreSQL as a background worker, for those who want no
separate process (see "The agent inside PostgreSQL" below). The extension is a packaging choice,
not a second implementation.

Configuration is the proxy's address and a registration key; as an extension, a few settings in
`postgresql.conf`. The agent registers the database's name, version and whether it is a primary or
a replica, so the proxy needs no configuration per database and routes writes to the new primary
after a failover.

Two costs remain: the database host needs outbound access to the proxy, which some locked-down
networks block, and the extension form still needs a restart.

The user accepted the agent's design on 2026-12-05: yamux streams in one WebSocket per proxy, a
file of hashed registration keys bound to databases, the proxies listing each other in the state
database, passwordless logins refused in every mode, the agent before an `[[upstream]]` for the
same database, and `PGAGENT_*` variables. How to run it is in
[the agents guide](https://www.postgrejs.com/docs/guides/gateway/agents).

### The tunnel

```
agent --wss--> proxy :9443        one tunnel per proxy, opened by the agent
  control stream   registration, heartbeats, the list of proxies, locked roles
  other streams    one per browser connection: the PostgreSQL bytes, unchanged
```

**A WebSocket over TLS.** The agent connects to the proxy's agents' listener the way a browser
connects to its client listener. It shares the TLS and WebSocket code the proxy already has, and,
unlike a protocol of its own on a raw TLS port, it passes through networks that let only HTTPS out.
The agents' listener is a port of its own (`[agents] listen`), so it can have its own firewall
rules and its own certificate, and a browser can never reach it.

**yamux inside the WebSocket.** Every browser connection becomes a stream inside the agent's
tunnel. Streams need flow control: without it one browser that reads slowly fills the tunnel's
buffers and stalls every other session on it. yamux has per-stream windows and is a fixed,
documented format. Two alternatives lost:

- Framing of our own (stream id, type, length) is a page of code until flow control, which is
  where such protocols get their bugs.
- A TCP connection per session, with the agent keeping a few spare ones open to each proxy, needs
  no multiplexing: the operating system does the flow control. It costs a handshake and a TLS
  setup whenever the spares run out, about one round trip more per login under load, and many
  more connections through firewalls that count them.

The crate is `tokio-yamux`, not libp2p's `yamux`. It runs on tokio's own I/O traits, its `Control`
opens a stream from any task without a lock around the session, and it has no `unsafe`; libp2p's
crate is built on `futures` I/O and would need an adapter on every stream. yamux's own keepalive
is off, and the `ping` on the control stream is the one heartbeat. The published crate (0.3.21)
let one unread stream stall its whole session: it stopped reading the connection while a stream's
queue of 8 frames was full, so one slow `COPY` held up every login on the tunnel. The workspace
builds a patched copy, `gateway/vendor/tokio-yamux` (2026-12-07), whose `PATCHED.md` explains the
fix and when the copy can go; the fix is offered upstream as nervosnetwork/tentacle#486.

**The control stream** is the first stream the agent opens. yamux keeps id 0 for the session
itself and numbers the client's streams from 1, so the proxy takes whichever stream arrives first
as the control stream, and every later stream is one it opened for a login. Control messages are
length-prefixed JSON: they are rare and small, and JSON keeps them readable in a packet capture
and easy to extend. A message of a type a side does not know is read and ignored, like an unknown
field, so a later version can add messages without breaking older agents. The PostgreSQL bytes in
the other streams are never wrapped.

**Versions.** The agent's `hello` carries `v`, the newest protocol version it speaks, and `min_v`,
the oldest, left out when it speaks only one. A proxy speaks every version from the oldest it
still supports to its own and picks the highest both sides know, so a proxy upgraded before its
agents keeps them working.

**The handshake.** A request that is not a WebSocket upgrade gets 426, one without the
`postgrejs.tunnel` subprotocol 400, and one whose key is not in the file 401, all before yamux
starts. The agent checks that the answer names `postgrejs.tunnel`, which tells a proxy's browser
listener, given by mistake, from its agents' listener. A `ws://` gateway that is not a loopback
address is warned about at startup. A refusal inside the tunnel is delivered before the tunnel
closes: the proxy sends `refused`, closes the control stream and gives yamux a second to flush it,
since aborting at once lost the message.

**Liveness.** Each side pings on the control stream every 15 seconds and takes a tunnel silent for
45 as dead. A dead tunnel ends its streams: the browser gets close code 1011, and a client with a
`reconnect` hook connects again, through another tunnel if one is up. The agent dials again after
a wait that starts at one second, doubles to a minute and is drawn between half the wait and all
of it, so a restarted proxy is not hit by every agent at once. A tunnel that got as far as a
`welcome` resets the wait, so an agent dropped by a restarted proxy comes back within a second or
two.

### Registering, and the registration key

The `hello` lists the databases the agent serves, each with its server version and whether it is
a primary or a replica. The agent reads them through its monitor URL before every dial and again
every minute: `pg_database` for the names (those it is configured to serve, or every one that
allows connections with `databases = ["*"]`), `version()`, and `pg_is_in_recovery()`. When the
list changes (a primary turned replica, a database created or dropped) it sends `update`, which is
how a failover reaches the proxies. A reading that fails is logged and leaves the list as it was.
A database named in the settings that the server does not have, or that does not allow
connections, is left out with a warning.

A tunnel is authenticated twice. The agent checks the proxy's certificate like any TLS client,
against the system's roots or a `ca_file`. The proxy checks the agent's registration key, sent in
the handshake as `Authorization: Bearer <key>`, which an agent can set where a browser cannot.

The key is bound to the databases it may register. An agent that registers `accounting` receives
every login to `accounting`. SCRAM still keeps the password from it, but it could accept the login
itself and read whatever the application then sends, so a key that one team gets for its own
database must not let it register another team's. The proxy reads `registration_keys_file`, one
line per key: the SHA-256 of the key and the databases it admits. The file holds only hashes, so
it leaks no key.

- A key is `pgak_` and 32 random bytes in base64url, so one pasted into a log or a repository can
  be found by its prefix.
- A `*` in a line stands alone, never next to named databases, because a line with both would be
  read two ways.
- `postgrejs-gateway agent-key` prints the key and then its file line on standard output, and what
  each one is for on standard error, so a script can read the two lines without the explanations.
- A key is revoked by deleting its line. A `SIGHUP` reload closes, with a `refused`, every tunnel
  whose key is gone or no longer admits all its databases. A file with errors leaves the keys as
  they were.
- A key that is in the file but does not admit a database in the `hello` is refused inside the
  tunnel, with the database named, since only the `hello` says which databases the agent has.

Every proxy needs the same file. A table in the state database would spare that and make keys
plain SQL, but a single proxy without a state database could not use it, so the file came first;
a table can be added later without changing the agent.

### Routing a login through an agent

A login to `shop` goes to an agent that registered `shop` as a primary. With several, such as two
agents on one host for redundancy, the proxy picks the one with the fewest open streams. With no
agent for it, the login goes to an `[[upstream]]` that takes `shop`, and with neither it gets
`3D000`. A proxy with an agents' listener needs no `[[upstream]]` at all.

Replicas are registered but not used. Choosing one needs the client to say it wants a read-only
session, and the `StartupMessage` has no standard parameter for it: libpq's
`target_session_attrs` is decided on the client and never sent. That waits for a design of its
own.

On the agent, a new stream is a new connection to the local server, over the Unix socket in
`[backend] socket` (PostgreSQL's socket directory, for port 5432, or the socket file itself) or
TCP to `[backend] address`. Its first bytes are the browser's first message, and from then on the
agent copies bytes both ways, as the proxy does. A server that cannot be reached gets the client
the `ErrorResponse` PostgreSQL sends when it cannot take a connection, `08006`, rather than a
closed stream. A cancel request is a stream of its own. The proxy routes it by the backend key it
saw at login, and sends a cancel it has no record of to every agent. On Windows the agent reaches
its server over TCP only.

### The agent's configuration

The agent's settings follow the proxy's rules: flags over `PGAGENT_*` variables over the file,
strict keys, `version = 1`, `_file` twins for secrets, `--check`, `--print-config`, and a reload on
`SIGHUP` that takes a new key and log level and reports every other change as needing a restart.
The key itself has no flag, which would show it in the process list: it comes from `PGAGENT_KEY`
or `key_file`, and must start with `pgak_`. The file:

```toml
version = 1
gateway = "wss://gateway.example.com:9443"
key_file = "/run/secrets/agent-key"
# ca_file = "/etc/postgrejs-agent/ca.pem"

[backend]
socket = "/var/run/postgresql"       # or address = "127.0.0.1:5432"
databases = ["shop", "accounting"]   # or ["*"]
monitor_url_file = "/run/secrets/agent-monitor-url"
# token_socket or token_address: the route for token logins

[validator]                          # with a token route: the module's socket
socket = "/run/postgrejs-agent/validator.sock"
group = 70
uid = 70

[log]
format = "text"
level = "info"

[metrics]
listen = "127.0.0.1:9091"            # /metrics, /healthz, /readyz; none by default
```

The proxy's side is its `[agents]` section: `listen`, `advertise`, `registration_keys_file`, and a
`[agents.tls]` certificate and key of its own.

### Logins the server lets in without a password

An agent on the database host connects over the Unix socket, and `pg_hba.conf` often trusts local
connections: `local all all trust` in many images, or `peer`. Relayed through the agent, a login
from the internet would then be let in as any role without a password. TCP to `127.0.0.1` has the
same risk under `host all all 127.0.0.1/32 trust`.

So the proxy refuses any login the server accepts without asking for a password, in every mode,
`[[upstream]]` logins included. After a `StartupMessage` it holds the server's answer back until
the first authentication message or `ErrorResponse` has arrived, passing over a
`NegotiateProtocolVersion`. If that message is `AuthenticationOk`, the client gets none of the
server's bytes, only `28000` with "login refused for role", and the log names the server and the
reason. `allow_passwordless = true` (`--allow-passwordless`) lets such logins through, for a
network nobody else reaches. It is a setting of the whole proxy, though the file has it under
`[agents]`; changing it needs a restart, and a proxy that allows it warns at startup.

The agent checks the same thing once, when it starts: it logs in through `[backend]` as the monitor
URL's role without the password, and warns (`passwordless_server`) if the server lets it in. It does
not refuse to start, since whether such logins may go on is the proxy's setting.

Through an agent the proxy goes further and relays only SCRAM: see "Only SCRAM through an agent"
under Authentication.

### Roles locked in PostgreSQL, through the agent

In classic mode the proxy reads `pg_roles` through its monitor URL. In agent mode the agent already
reaches the server, so every `monitor.interval` the proxy sends each agent `check_roles` with the
roles of its own sessions on that agent's databases, and nothing when there are none. The agent
runs the monitor's `pg_roles` query through its own monitor URL and answers `locked` with any role
that can no longer log in, and the proxy ends those roles' sessions on that agent's databases. Two
agents that serve one database are both asked. The proxy needs no URL, and no password, for a
database it cannot reach.

### The agent inside PostgreSQL

Decided on 2026-12-06. The standalone agent has to be installed, started with the server,
restarted when it dies and stopped before an upgrade, and a token login crosses a Unix socket
between the validator module and it. The library `postgrejs_agent` runs the same agent as a
background worker instead: the postmaster starts it, restarts it and stops it with the server, the
tickets live in shared memory, and the settings go in `postgresql.conf`. The binary stays the
default and stays supported, since the extension needs `shared_preload_libraries`, so a restart,
and a managed service will not load it. An operator picks one or the other for a server, never
both.

**The name.** The extension is a library of its own, `postgrejs_agent`, and `pg_hba.conf` names its
validator with `validator=postgrejs_agent`. The C module `postgrejs_gateway` stays as it is, for the
standalone agent. One name for both would mean two setups, one with a socket and a process, the
other with a preload and a restart. An operator who moves from one to the other changes two lines.

**PostgreSQL 18 and 19.** pgrx 0.20 builds for 15 to 19 and the relay needs nothing from 18, but
token logins do, and every major is another build, another CI job and another release archive. So it
began with 18 alone, 19 was added on 2027-01-01, six weeks after its release, and majors before 18
follow when someone asks. One build serves one major, chosen by the crate's feature, `pg18` or
`pg19`. 19 changed two things for the library: the validator's result has one more field at its end,
`error_detail`, and `log_min_messages` is an array with a level for each type of process, of which
the worker reads the one for background workers. `Port` up to `database_name` and the number of
`AddinShmemInitLock` are the same in the headers of 18.7 and 19.0, and the shared memory functions
it calls, which 19 names legacy, still work. The worker needs no `CREATE EXTENSION`: it has no SQL
objects, and the crate builds with pgrx's `no-schema-generation` feature.

**One thread.** PostgreSQL is not thread-safe, answers its signals with handlers that set flags and
its latch, and reports errors by `longjmp`. The worker runs tokio's `current_thread` runtime on its
own thread, so every task runs there. tokio still starts threads for blocking work (`getaddrinfo`,
`tokio::fs`), so the worker blocks every signal before it builds the runtime and unblocks them on
its own thread only, and those threads inherit a mask that keeps the postmaster's signals away.
pgrx panics when another thread calls into PostgreSQL, so a mistake shows up in the tests rather
than corrupting anything. One core turned out to be enough. Measured on 2026-12-06 in one Linux
container (Docker Desktop, 8 cores, aarch64) with PostgreSQL 18.7, a proxy and its clients in one
test process, and the agent pinned to one core with `taskset` except in the last row:

| Agent | 32 clients, `select 1` | 8 clients, 20 MB results |
| --- | --- | --- |
| Extension, one thread | 135,000 queries/s, 0.79 cores | 2.24 GB/s, 0.99 cores |
| Binary on one core | 135,000 queries/s, 0.89 cores | 2.21 GB/s, 0.98 cores |
| Binary on 8 cores | 127,000 queries/s, 1.33 cores | 2.33 GB/s, 1.72 cores |

With small queries the agent is not the limit; with large results one core relays 2.2 GB/s and
seven more add 5 %. The load tool is not in the repository. Should one core ever not be enough,
the same signal mask makes a multi-threaded runtime possible.

**Signals.** `tokio::signal` would install handlers that replace the postmaster's, so the worker
keeps PostgreSQL's own (pgrx's `BackgroundWorker::attach_signal_handlers`), and a task reads their
flags every 100 ms. On `SIGHUP` the worker calls `ProcessConfigFile` and hands the agent its new
settings. On `SIGTERM` it drops the agent's future and then the runtime, which closes the tunnels;
a server shutdown ended the tunnel 117 ms after `pg_ctlcluster stop -m fast`. The same task stops
the worker when the postmaster has died.

**Errors and restarts.** A Rust panic becomes an `ERROR` at pgrx's guard, which ends a background
worker, and `bgw_restart_time` of 5 seconds has the postmaster start it again, as systemd restarts
the binary. A reload that changes a setting the binary would need a restart for restarts the
worker: it exits with code 1 and comes back five seconds later with the new settings. A reload whose
settings have errors changes nothing; a worker whose settings have errors from the start waits for
a reload that fixes them. The errors name the settings ("no gateway: set
`postgrejs_agent.gateway`" rather than "pass --gateway").

**Settings** are one per field of the agent's settings, under `postgrejs_agent.`. Most are
`PGC_SIGHUP`. `max_tickets` is `PGC_POSTMASTER`, since it sizes shared memory. All are
`GUC_SUPERUSER_ONLY`, so a role without privileges cannot read where the agent connects. The key is
never a setting: a superuser can read one from any session, and `ALTER SYSTEM` writes it to
`postgresql.auto.conf`. Only `key_file` names it. Two defaults come from the server itself:
`backend_socket` is the first of `unix_socket_directories`, at the server's own port, and
`monitor_url` is that socket as the server's OS user (read with `getpwuid`), the role `peer` maps
to. The worker reaches its own server the way the binary does, through ordinary backends over the
socket and `tokio-postgres` for the monitor. SPI would save the monitor's one connection at the
cost of a transaction on the worker's thread, interleaved with the relay, and of code the binary
does not share.

**The log** goes to `ereport` with a `postgrejs-agent: ` prefix, so it reaches `log_destination`,
CSV and JSON logs included, with the server's prefix. Errors and warnings become `WARNING`, because
an `ERROR` would end the worker; info becomes `LOG` and debug `DEBUG1`. The agent logs at debug when
`log_min_messages` is `debug1` or lower (on 19, the level for `bgworker`), and follows it on a
reload. A line from another thread goes to standard error.

**Starting.** `_PG_init` registers the worker when the library is in `shared_preload_libraries`,
with `BGWORKER_SHMEM_ACCESS` only and no database connection of its own, at
`BgWorkerStart_ConsistentState`, so it runs on a hot standby as well. It is therefore not in
`pg_stat_activity`, and registers as `<host>/postgresql-<pid>` so that the proxy's log names the
process. A library loaded later, by `oauth_validator_libraries` alone, registers no worker, has no
shared memory and does not define `max_tickets`: PostgreSQL ends a backend that defines a
server-start setting after start, and the first version did, so every token login on such a server
failed with FATAL. Its validator refuses every ticket and logs that the library must be preloaded.

**The workspace.** `crates/extension` is a member but not one of the `default-members`, so plain
`cargo build`, `cargo test`, `rman run lint` and the release's binaries leave it out; a machine
without a `pg_config` could not build it, nor could the Windows build. It needs no
`cargo pgrx init`: with `PGRX_PG_CONFIG_PATH` pointing at PGDG's `pg_config` and libclang
installed, `cargo build -p postgrejs-agent-extension` builds it, and the CI job
`gateway-extension` does that, lints it, preloads it into PostgreSQL 18 and runs its tests, and the
same for 19 with `--no-default-features --features pg19`.

**Distribution.** The release builds it on Ubuntu 22.04 for `x86_64` and `aarch64`, as
`postgrejs_agent-<version>-pg<major>-<arch>-linux-gnu.tar.gz` with a `.sha256`. Built that way for
18 on arm64 on 2026-12-06, the library is 3.3 MB and needs `libc`, `libm` and `libgcc_s` and nothing
past `GLIBC_2.34`, so it runs on Ubuntu 22.04, Debian 12, RHEL 9 and later, but not on Debian 11.

**What the two forms share.** The agent crate keeps its tickets behind a `TicketStore` trait (the
binary's `Tickets` in its own memory, the worker's shared table), writes its log through a sink the
worker sets with `log::set_sink`, and reloads through `Agent::reload`, so everything else is the
code the binary runs.

Set aside: the extension as the only agent, since it needs a restart and a server that loads
extensions; and the extension in C, which would be the second implementation ruled out above, the
tunnel, yamux, rustls and the registration all over again.

## Several proxies from the start

Several proxy instances behind one name is the first release, not a later one, because adding it
afterwards would change the token format, the tunnel protocol and the session store - all three
break clients and installed agents.

- **The tunnel.** An agent connected to one proxy is unreachable from the others, so it keeps a
  tunnel to each. Resolving the gateway's name to every address works only where DNS lists every
  proxy, as a Kubernetes headless service does, so the proxies list each other in the state
  database and tell their agents (below). Every proxy reaches every database directly, and the
  proxies need no mesh between them.
- **Tokens** verify on any proxy (below).
- **Sessions** live in a shared store with a cache in each proxy (below).
- **Version fields** in the tunnel handshake and in the token, so later changes are negotiated
  rather than breaking.

**How the proxies find each other**, settled on 2026-12-05. Each proxy with a state database records
the address agents can reach it at, `[agents] advertise`, in `gateway.proxies`, and the `welcome`
and a later `proxies` message carry the current list.

- `advertise` is a `host:port`, not a URL. The agent connects to that address but checks the
  certificate against the host name in its own `gateway` setting and sends that name as the
  `Host`, so the proxies behind one load balancer share one certificate made for the name.
  `advertise` needs a state database and an agents' listener, and a proxy refuses to start
  without them; a proxy with both but no `advertise` warns that its agents will reach it only
  through the name.
- The `welcome` carries the proxy's own address, so the agent knows which proxy the load balancer
  gave it and does not dial that one again directly. An older agent ignores the field, so the
  protocol version stays 1.
- The table is refreshed and read every 15 seconds on a round of its own, not on the session
  upkeep round, whose length follows `sessions.idle`. A row not refreshed for two and a half rounds
  is deleted, so a proxy one round late is not yet taken for a stopped one.
- The agent's first tunnel goes to the `gateway` name. Every other address on the list gets a
  tunnel of its own, dialled directly with the same backoff, and an address that leaves the list
  loses its tunnel. If the first tunnel is lost, the next one through the name may reach another
  proxy, and the direct tunnels follow the new list.
- On `SIGTERM` or `SIGINT` a proxy stops refreshing its row, sends `goaway` on every tunnel, routes
  no new login to an agent, deletes its row and, when it has agents, waits half a second for the
  message to arrive before it closes. The agent keeps the tunnel until the proxy closes it, and
  reports its end as the proxy shutting down.

Without a state database there is only one proxy, and the name is enough.

## The relay

The proxy relays binary frames only and closes on a text frame with code 1003. It writes everything
the client sent before its close to PostgreSQL before it shuts the TCP side, which is what a cancel
request needs. TLS uses rustls on the `ring` provider, so the release builds need no cmake or NASM.
The certificate and key are PEM files, and a `SIGHUP`, or the check of the files every minute
added on 2026-12-06, serves a renewed certificate without a restart (see
[gateway-config.md](gateway-config.md#certificates)).

Every option of the proxy can also be given as a `PGGATEWAY_*` environment variable, through clap's
`env` feature, with the flag winning, because the state and monitor URLs can carry a password and a
command line is readable by every user of the machine. A configuration file followed once several
upstreams, a reload on `SIGHUP` and a JSON log were asked for, since none of the three fits in flat
flags: [gateway-config.md](gateway-config.md).

## Authentication

PostgreSQL is the identity source; there is no second password. Its roles, `VALID UNTIL` and
`NOLOGIN` already say who may connect. Access tokens (below), decided on 2026-12-07, add an
exception for the first login: a token from the application's identity provider or made by the
proxy, that names the role, so that no database password reaches the browser.

**Login** is SCRAM between the browser and PostgreSQL, through the tunnel. SCRAM never sends the
password, so the proxy does not see it either. TLS ends at the proxy, so channel binding
(`SCRAM-SHA-256-PLUS`) cannot be offered; plain `SCRAM-SHA-256` is what works. The connection that
logged in stays open and needs no token.

### Reading the startup

The proxy waits for the client's first message before it connects to PostgreSQL, so a client that
sends nothing, or a first message PostgreSQL would refuse (close code 1002), never reaches the
database. It answers an `SSLRequest` or `GSSENCRequest` with `N` itself. A `CancelRequest` passes
through unread and needs no token: its secret key is its authorization.

After a `StartupMessage` the proxy finds where each of the server's messages ends, for the whole
session, from the 1-byte type and 4-byte length that start each one; it reads nothing else. It needs
the boundaries because it writes messages of its own into the stream, the token among them, and can
do that only between two of the server's.

The login counts as successful at the first `ReadyForQuery`, not at `AuthenticationOk`. PostgreSQL
sends `AuthenticationOk` once the password checks out, and only then checks that the database
exists, that the role may log in and the connection limits; the Rust tests against a real server
showed a login to a missing database failing after it.

### The gateway token

The token is for reconnecting: a dropped network, a reloaded page, a second connection. It is a
JWT with `sid`, `sub` (the role), `aud` (the target database), `kid` in the header, `iat`, `exp` and
`ver: 1`, signed with Ed25519 through `ring`. Nothing else goes in, since anyone holding it can
read it. Each proxy makes a key pair at startup and publishes the public half to the shared store,
so a restart means a new `kid`; any proxy verifies any token by its `kid`. No secret is
distributed, and key rotation falls out of the same mechanism. A key's `retire_at` is refreshed on
every upkeep round to the token lifetime plus two rounds ahead, so a key whose proxy stopped
retires once its last token has expired.

**Delivering it.** The proxy inserts the token as a `ParameterStatus` named
`postgrejs.gateway_token` right before the first `ReadyForQuery`, among the ones the server sends
there itself; a login that fails after authentication never gets one. The protocol lets the server
send `ParameterStatus` at any time and clients keep names they do not know, so a client that does
not care ignores it. A renewal goes the same way, between two of the server's messages. A
WebSocket text frame would have been taken for a broken relay by every client that exists, and a
separate HTTP endpoint would have needed credentials of its own to hand out the token, which is the
very thing the token is.

**Presenting it.** A browser's `WebSocket` cannot set an `Authorization` header, only the URL, the
subprotocol list and, by itself, cookies. The client asks for `postgrejs.v1` plus
`postgrejs.token.<jwt>`, and the proxy answers with `postgrejs.v1`, the trick Kubernetes uses for
bearer tokens. The token stays out of URLs, and so out of access logs and browser history. A cookie
would need the proxy and the page on the same site, `SameSite` set right and the `Origin` check as
the only defence against cross-site use, and a query parameter ends up in logs. The driver sends
the subprotocols only when it has a token, because Chrome fails a handshake that asked for
subprotocols when the server picks none, and a relay without sessions never picks one. A cancel
request goes without it.

**Checking it is two steps.** The signature and expiry first, which rejects a forged or stale token
without looking anything up. Then the `sid`, which is what makes revocation immediate; the token's
lifetime stops being what security rests on. Both run on each new connection and reconnect, not on
each query, since a WebSocket lives long. A token that fails any check (signature, expiry, a session
that has ended) closes the connection with 4003 before PostgreSQL sees it, the code of a revoked
session, because either way the session the client thought it had is gone. A token whose `sub` or
`aud` does not match the `StartupMessage` closes it with 1008, a policy violation, since that is a
client mistake or an attack. The driver forgets a token refused at login (4003 or 1008) and logs in
again without it at once, which is what a page reloaded after the idle timeout needs. A login that
joins a session and names no role gets the session's role.

**Where the browser keeps it.** In memory by default: a reloaded page then logs in again and starts
a new session, and nothing in storage can be read by an XSS. `PgSocket` takes the token out of the
`ParameterStatus` stream, so it never lands in `sessionParameters`, which applications log. A
`Connection` keeps its token, a `Pool` one for all its connections, and `gatewayTokenStore` (`get`
and `set`) replaces either; an application that wants a reload to keep its session keeps the token
in `sessionStorage`, for example, and accepts that an injected script can read it there. That
choice belongs to the application, not to the driver.

**Lifetimes**, decided on 2026-12-04 as defaults that are proxy settings: the token lives 10
minutes and is renewed in-band after about 6; a session ends 30 minutes after it was last used and
12 hours after it opened. A laptop that slept past the token's lifetime logs in again on wake.

**Logging out.** A client that closes its WebSocket with code 4001 ends the whole session, not only
that connection; browsers let an application send codes from 3000 to 4999. The driver exposes it
as `close({ logout: true })`.

### The session store

A table in a small PostgreSQL database that belongs to the proxy cluster, not in the customer's
database: classic mode then needs no schema in the customer's database, and each proxy holds a
single `LISTEN` connection. In a small installation it may sit on the customer's server, as a
database of its own, never as a schema inside the customer's. Decided on 2026-12-04.

- **The schema** has `gateway.sessions` (one row per login: `sid`, role, database, when it opened,
  its absolute expiry and when it was last used), `gateway.keys` (each proxy's public key with its
  `retire_at`; private keys never leave the proxy's memory) and, since version 2,
  `gateway.proxies`. A trigger on deleting a session runs `pg_notify('gateway_revoke', sid)`.
- **Migrations.** A proxy creates or upgrades the schema at startup under an advisory lock, with a
  version row, and refuses a database whose schema is newer than it knows. Every proxy sharing one
  database therefore has to be upgraded together.
- **The cache.** In memory a proxy keeps only the sessions it has connections in, and asks the
  database about any other.
- **The idle timeout counts across proxies.** Every proxy marks the sessions it has connections in
  as used a few times per idle period, and every proxy deletes the sessions unused for longer, which
  closes them everywhere through the same trigger.
- **Without a state database** (no `--state-url`) the proxy keeps sessions and its key in memory
  and warns that it runs as a single instance. Tests and development need nothing more.
- **TLS to the state database**, and to the monitor URLs of the proxy and the agent, came on
  2026-12-06. The URL's `sslmode` decides, as in libpq, and the user chose that `require` also
  checks the certificate and its name, which libpq leaves to `verify-full`, while `prefer` checks
  it only against a CA file given for it, so that Debian's and Ubuntu's self-signed default keeps
  working. tokio-postgres reads no `sslmode` beyond `require`, nor `sslrootcert`, which is why the
  CA file is a setting of its own (`state.ca_file`, `monitor.ca_file`, the agent's
  `backend.monitor_ca_file`). The connector is `crates/core/src/pg_tls.rs`.
- **Channel binding**, added the same day at the user's request: `tls-server-end-point`, the
  certificate hashed with its own signature's hash, read from the certificate by a few lines of DER
  rather than a parser crate. SHA-256 stands in for MD5 and SHA-1 as RFC 5929 says. Ed25519 names
  no hash, nor does PostgreSQL bind to it; RSA-PSS keeps its hash in parameters the reader does not
  take, and ring has no SHA-224, so those three go without binding, and `channel_binding=require`
  refuses them. Under `prefer` binding stops a man in the middle only if he lets TLS through with a
  certificate that can be bound; `require` stops him outright, even where the certificate goes
  unchecked.

### Revocation

A token that expires does not close a WebSocket, and PostgreSQL itself does not end existing
sessions on `ALTER ROLE ... NOLOGIN`. Revoking is plain SQL, `delete from gateway.sessions where
role = 'alice'`, so no admin API is needed: the trigger notifies every proxy. Each proxy keeps a
map from `sid` to its open connections, and on a revocation, or a client's logout, closes those
WebSockets with 4003 and shuts their backends. The driver reports that as a `ConnectionLostError`
with `sessionEnded` set, not as a network error, and nothing reconnects after it.

A proxy can miss a `NOTIFY`. After its listening connection breaks it checks its sessions against
the database. That connection only reads, so a path cut without a RST went unnoticed for about two
hours; since 2026-12-07 it gets keepalives that notice a dead path within about a minute, where the
state URL sets none, and the upkeep round ends every session the database no longer has, which
covers a revocation missed by any route.

Revocations made outside the proxy (`NOLOGIN`, an expired `VALID UNTIL`, `DROP ROLE`) are found by
reading `pg_roles` every `--monitor-interval`, a minute by default, because event triggers do not
fire for commands on roles. That needs `--monitor-url` to the customer's database, as any role,
since `pg_roles` is readable by everyone; through an agent the agent runs the query (see "Roles
locked in PostgreSQL, through the agent"). Only the roles of sessions with connections are read: a
session without any can only be used again through a new login, which PostgreSQL refuses for such
a role. A bad monitor URL stops the proxy at startup; a server that cannot be reached later is
tried again on the next round. Without a monitor URL a locked role keeps its open sessions until
they end on their own or are deleted from the store.

A changed password cannot be seen this way: reading `pg_authid` takes a superuser, and asking for
one is out of the question. An application that changes a password and wants the old sessions
gone deletes them from the store.

### Token logins on PostgreSQL 18

After login the proxy does not know the password, yet a reconnect or a pool's next connection has
to reach PostgreSQL as the user. Connecting as a gateway role and running `SET ROLE` was rejected:
with raw SQL passing through, the user can `RESET ROLE` back to the gateway role. PostgreSQL 18's
`oauth` authentication solves it properly: since phase 5, decided on 2026-12-05, a connection with
a live token logs in through it as the session's role. The browser does not change: it gets an
`AuthenticationOk` where it used to get a SCRAM request, which postgrejs already handles as it does
a server that trusts the connection.

**How PostgreSQL 18 checks a bearer token**, read from its documentation and from `auth-oauth.c`
and `hba.c` on `REL_18_STABLE`:

- `pg_hba.conf` names the method `oauth` with two required options, `issuer` and `scope`, which only
  go into the error a refused client gets; the server checks neither. `validator` picks a library
  when more than one is loaded, and `delegate_ident_mapping=1` makes the validator's answer final
  for the requested role. `oauth` is allowed on `local` lines as well as on `host` lines.
- `oauth_validator_libraries` lists the modules, each exporting `_PG_oauth_validator_module_init`.
  Only `validate_cb` is required; it sets `authorized` and, optionally, `authn_id`, which
  `log_connections` shows as the identity. Returning `false` means the validator itself failed.
- The wire exchange is SASL with `OAUTHBEARER` (RFC 7628), and a refused token gets a
  `SASLContinue` with a JSON error, which the client answers with a single `\x01` before the server
  sends `28000`. The token is checked only for its characters.
- The validator runs inside the backend, during authentication, under `authentication_timeout`,
  and should wait with `WaitLatchOrSocket` rather than block.

**The validator before the extension.** `oauth_validator_libraries` is `PGC_SIGHUP`: a reload
picks it up, while shared memory goes only to `shared_preload_libraries` and takes a restart. So a
validator that asks the running agent over a local socket came first, with no restart and no new
process; the extension later moved the lookup into shared memory without changing anything the
proxy or the browser sees.

**Two routes to the server.** `pg_hba.conf` chooses a method from the connection's type, address,
database and role, not from what the client can send, yet a first login has to use SCRAM and a
token login `oauth`, from the same agent, for the same role and database. So the agent gets a
second backend for token logins, `[backend] token_socket` or `token_address`, and the operator
writes an `oauth` line for that route. `pg_hba.conf` matches the address a connection comes from:
a second loopback address such as `127.0.0.2` is no route of its own, since Linux connects to it
from `127.0.0.1`, so the tests use `::1` for the token route and `127.0.0.1` for the usual one.
Before each dial, until a check gets an answer, the agent logs in on the token route as the monitor
URL's role and looks for `OAUTHBEARER` in the server's `AuthenticationSASL`. Only a `true` sets
`token_logins` in its `hello`, and the first answer holds for as long as the agent runs.

**The ticket.** Handing PostgreSQL the browser's JWT would have needed every proxy's public key and
the session store on the agent, for a token valid for minutes. Instead the proxy, after checking
the token, issues a ticket for that connection: 32 random bytes in base64url, bound to the role,
the database and the `sid`, valid for 30 seconds and used once. It travels as two extra
`StartupMessage` parameters, `postgrejs.ticket` and `postgrejs.session`, on the stream the proxy
opens for the login, and only to an agent whose `hello` offered token logins. The agent reads the
first message whole (on a token route only; otherwise it copies bytes as before), takes the
parameters out, keeps the ticket, connects through the token route and sends the rest. On the
stream itself the ticket can never arrive after the login it belongs to, where a control message
would race it, and the tunnel needs no new message type. Since the agent trusts a ticket it finds
in the startup, the proxy closes with 1002 any client that sends those parameters itself.

**The exchange.** The proxy holds the server's answer back, as for the passwordless check. When it
is an `AuthenticationSASL` that lists `OAUTHBEARER`, the proxy answers with the ticket itself, and
the client gets the server's bytes from `AuthenticationOk` on. The validator asks for the ticket
with the role and the database, the ticket is taken out of the table, and the validator sets
`authn_id = "postgrejs-gateway:<sid>"`, so the server's log, and `system_user`, name the session.
The passwordless check does not run on such a login, since the server did ask for a credential. On
a refused ticket the proxy sends the lone `\x01` the RFC asks for, so the server logs a failed
authentication rather than a lost connection, and reads its `ErrorResponse` for the log.

**Falling back.** If the token route asks for SCRAM, refuses the ticket, or takes more than ten
seconds, the proxy has not yet sent the browser a byte of that server connection. It opens a new
stream through the same agent without a ticket, writes the client's bytes to it as they came, and
logs a warning (`token_login_failed`). A broken token route costs one connection per login and a
line in the log, and no client fails because of it. Only a token login gets a ticket: a first
login, a cancel, and every login to an `[[upstream]]` or an agent without token logins go as
before.

**The validator module**, `gateway/validator/postgrejs_gateway.c`, is C built with PGXS. It needs
`palloc`, `MyProcPort` and the latch functions, which C reaches with no bindings, where pgrx would
have brought `cargo-pgrx`, an initialised PostgreSQL per version and a longer CI job for a module
of about 300 lines.

- It reads `postgrejs_gateway.agent_socket` (`PGC_SIGHUP`, no default: empty refuses every ticket
  and says why). A client cannot set it, since startup options apply only after authentication.
- It believed any process at the socket path until the review of 2026-12-07, so a local user who
  bound it while the agent was stopped could answer `ok` and, with `delegate_ident_mapping`, log in
  as any role. It now checks the peer with `getpeereid()` against `postgrejs_gateway.agent_uid`
  (`-1` by default, the server's own user).
- The question and the answer are fields ended by a zero byte (the ticket, the role and the
  database; then `ok` and the `authn_id`, or `no` and the reason), not JSON: no name PostgreSQL
  accepts can hold a zero byte, so the module needs no JSON reader and no escaping.
- When the agent says `no`, the module returns `true` with `authorized` false and logs the reason;
  when it cannot ask (no socket, nobody listening, no answer within two seconds, an answer it cannot
  read) it returns `false`. Both end in `28000`, the proxy's cue to fall back. It logs at
  `LOG_SERVER_ONLY`, so nothing reaches the client, and waits through `WaitLatchOrSocket` with
  `WL_EXIT_ON_PM_DEATH`, so the backend still answers its interrupts.
- The agent's side, `[validator]`, takes a group id and a user id as numbers, so it needs no lookup
  in the system's user database. Without a group the socket has mode `0600`, with one `0660`; the
  agent answers its own user and the `[validator] uid`, read with `SO_PEERCRED`, and closes on
  anyone else. A socket a stopped agent left behind is replaced; anything else in its place stops
  the agent. Even a process that got past those checks could do little: a ticket it does not hold
  is worth nothing.
- The release builds the module on Ubuntu 22.04 for `x86_64` and `aarch64`, as
  `postgrejs_gateway-<version>-pg<major>-<arch>-linux-gnu.tar.gz`, for 18 and, from the same source,
  for 19. Built there it needs `GLIBC_2.17` and
  nothing but libc. Each archive gets a `.sha256` of its own, because the binaries' `SHA256SUMS` is
  written by their own job and a second writer would race it. There is no LLVM bitcode
  (`with_llvm=no`): the module is too small for JIT inlining to matter, and the runner then needs
  no clang.

**In the extension** the tickets are a fixed-size table in shared memory instead: entries of one
shape (240 bytes), `postgrejs_agent.max_tickets` of them (1024 by default, 240 kB), behind one named
`LWLock` and allocated with `ShmemInitStruct`. pgrx's `PgLwLock` was not used, because it fixes the
size at compile time. The table's rules live in the agent crate (`postgrejs_agent::slots`), the same
rules in the same words as the binary's `Tickets`, so unit tests check them on any machine; the
extension adds the memory, the lock and the clock. A full table, or a name longer than 63 bytes,
drops the ticket with a warning, and the login falls back to the password. pgrx has no bindings for
`libpq/oauth.h` and declares `Port` opaque, so the four types and the start of `Port` as far as
`database_name` are restated in Rust, and the build checks that offset against 384, measured with
`offsetof` against the 18.7 and the 19.0 headers on 64-bit Linux. A full-table test fills a table of
16 with token logins that `pg_hba.conf` rejects, so that no backend takes their tickets.

**The driver** needed no change. `password` may be a function, and postgrejs calls it only when the
server asks, so with token logins it is asked for a session's first login and after the session has
ended. An application that would rather not keep the password in memory asks the user from there.

**Before PostgreSQL 18** there is no equally clean path: every new connection runs SCRAM again, with
the password held in the tab's memory.

Set aside:

- **Classic mode.** The validator would have to check the JWT with every proxy's public key and
  reach the state database from inside every backend, on servers that are mostly managed and would
  not load the module anyway.
- **Choosing the method from the startup.** No `pg_hba.conf` field sees anything the client sends
  apart from the role and the database, both real names. Two routes is the only way.
- **`trust` on the token route, with the proxy as the guard.** That is exactly the passwordless
  login the proxy refuses: anyone who could reach the route locally would be any role.

### Access tokens

Decided on 2026-12-07 and released in the gateway's 1.0.0, though first planned for 1.1.0. Token
logins spare every login after a session's first, but the first is still SCRAM, so the page has to
be given the role's password. Many applications will not hand a database password to a browser,
and one that already signs its users in has no wish to ask them for a second password. So the first
login can present an access token instead: the proxy checks it, maps it to a role and logs in as
that role through the token route, and the session is then like any other. The token comes from
the application's identity provider, as an OpenID Connect JWT, or from the proxy itself, as a
long-lived token made for one role (a kiosk, an internal tool, a script).

**Only through an agent on PostgreSQL 18 or later.** Logging in as a role without its password needs
the `oauth` route. Keeping every role's password in the proxy's secrets would cover classic mode and
older servers, but it makes the proxy a password vault that ends up in every backup of its
configuration. An access token login to a database no agent with token logins serves gets `28000`,
and so does one whose token route fails, since there is no password to fall back to. A reconnect
with the gateway token of such a session goes to an agent that takes token logins when one serves
the database.

**Presenting it.** An identity provider's JWT often runs to a kilobyte or two, and a large header is
the first thing a load balancer or a CDN truncates or refuses, so it does not go in a subprotocol.
The client sends it as a `StartupMessage` parameter, `postgrejs.access_token`, which the proxy
checks and takes out before any server sees the connection; PostgreSQL allows a startup of up to
10,000 bytes. `user` may be empty, and the proxy fills in the token's role; a client that named
another role gets `28000`, since one that asked for `alice` and would silently be `bob` is a bug
nobody should find in production. A login that also presents a gateway token rejoins that session,
and the access token is taken out all the same. The driver's `accessToken` option, a string or a
function, is sent only to a `ws://` or `wss://` host and is an error with any other: PostgreSQL
would keep an unknown dotted parameter as a custom setting, readable with `SHOW` for the whole
session. The function is asked at each login that presents no gateway token. With it set, `password`
is not asked for, and `user` is only what the configuration gives, since `PGUSER` and the
`postgres` default would name a role the token is not for.

**Identity provider tokens.** One `[[access.oidc]]` block per issuer, picked by the token's `iss`;
an `iss` that is not configured is refused without a request to anyone.

- The proxy reads the issuer's discovery document, whose `issuer` must be the configured one byte
  for byte, and fetches only its `jwks_uri`. A token's `jku`, `x5u` and `jwk` headers are not read,
  and one with `crit` is refused.
- `RS256`, `ES256` and `EdDSA` are accepted; `none` and `HS*` are refused whatever the header says.
  A key's `alg`, when given, must be the token's, its type must fit the algorithm, and keys for
  `enc` are passed over.
- `iss` must equal `issuer`, `aud` must contain `audience`, and `exp` and `nbf` are checked with a
  minute of leeway.
- The role is `role_claim` (`sub` by default), a string of 1 to 63 bytes with no NUL, matched
  against `roles`, exact names or `*` patterns: PostgreSQL would cut a longer name past what the
  patterns were asked about, and a NUL would end the startup parameter and start another. The
  database must be one of `databases`. The proxy checks the name; it never invents one.
- The keys are fetched in the background, at start and every hour, so a login with a known `kid`
  never waits on the network, and again on an unknown `kid`. Fetches from one issuer stay a minute
  apart, a failed one included, so made-up `kid`s cannot make the proxy hammer the provider, and
  while a provider is down its tokens get `28000` at once.
- Requests go over `https://` only, checked against the issuer's `ca_file` or the system's
  certificates, follow no redirect and read at most 1 MiB; plain `http://` is allowed to this
  machine, for the tests. A proxy on a system with no certificates of its own does not start until
  each issuer has a `ca_file`. `[[access.oidc]]` takes effect at a restart.

**Tokens the proxy makes.** `postgrejs-gateway access-token kiosk shop --expires 90d` prints a token,
`pgat_` and 43 characters of base64url, and the line for `[access] tokens_file`: its SHA-256, the
role, the databases separated by commas (`*` for every one) and, optionally, the last day it works,
in UTC. As with registration keys the file holds only hashes. A token that starts with `pgat_` is
looked up there and nowhere else. Deleting the line and sending `SIGHUP` revokes it and ends the
sessions it opened, but only on the proxy that opened them, which remembers that in memory; with
several proxies a session opened elsewhere runs until it ends the usual way. Moving the tokens into
the state database would close that, and would spare keeping the same file on every proxy, but it
would make them depend on `--state-url`; it can come later without changing the token's format. A
session opened with a provider's token is not tied to the file, so a reload leaves it alone.

**Whom a token may become.** An identity provider's tokens are handed around far more freely than
database passwords, so an access token never logs in as a role that is a superuser or has
`REPLICATION` or `BYPASSRLS`, or can `SET ROLE` to one that does (none of the three is inherited),
or is a member of `pg_execute_server_program`, `pg_read_server_files` or `pg_write_server_files`,
each a way to a superuser. Such a role keeps logging in with its password. The proxy marks the
login with `postgrejs.access_login` beside the ticket, and the agent takes the mark out and asks
`pg_roles` through its monitor URL, one connection per login, before it keeps the ticket. A check
that fails, or a server that cannot be reached, refuses the login with `28000`. An agent says in its
`hello` that it checks (`access_logins`), and the proxy sends access token logins only to such an
agent. The first design had the agent report the excluded roles ahead of time; it changed while it
was built, the same day, because such a list is stale the moment a role is altered, and "can
become" depends on the role being asked about. The check runs when the access token logs in: a
reconnect with the gateway token is not checked again, and the role could be altered within the
length of one login, which only a check inside the validator could close.

**The session's life** does not end with the access token, which lives minutes where a session
lives hours. An application that wants a user's sessions gone when they sign out ends them itself,
with `close({ logout: true })` or a `DELETE` in the state database. A session that died with its
token would close a user's connections in the middle of their work every few minutes. The log names
how a login was made: `logged in as kiosk to shop with an access token`.

Set aside: the provider's token straight to PostgreSQL 18, which would need a validator per
provider on every server and would not cover the proxy's own tokens; and the access token in a
subprotocol, for the size reason above.

### Only SCRAM through an agent

Decided by the user on 2026-12-07, before the first release: through an agent the proxy relays a
login only when the server asks for SCRAM, or for `OAUTHBEARER` on the token route. A server that
asks for a cleartext or MD5 password, GSSAPI or SSPI gets the browser a `28000` from the proxy
instead, and the log says `method_refused`. A review found that the driver answers a cleartext or
MD5 request, so anyone holding a registration key, or a compromised agent host, could collect
passwords from browsers, against the promise that SCRAM keeps the password from the agent. A role
behind an agent with an `md5` line in `pg_hba.conf` can no longer log in through it, and
[the agents guide](https://www.postgrejs.com/docs/guides/gateway/agents#login-methods) tells its
owner to switch the role to SCRAM. `[[upstream]]` servers, which the proxy reaches itself, are
not limited this way.

### Origin

A WebSocket handshake is not subject to CORS. The proxy checks the `Origin` header against a
configured allowlist, or a page on another site could open a connection with the user's cookies.
An empty allowlist admits no browser. A request with no `Origin` header is let through, because
only a non-browser client omits it, and such a client can forge the header anyway.

## The client contract

Reconnecting is a new PostgreSQL session: temporary tables, prepared statements and `SET` values
are gone. The browser client reports a reconnect as an event and never resumes silently in the
middle of a transaction. This is part of the first release's API, because applications will be
written against whichever behaviour ships first.

Reconnecting is opt-in, through a `reconnect` hook that returns a delay or `false`, as the user
decided on 2026-12-05: by default a connection that drops stays closed, as it always did, and
neither `pg` nor `postgres.js` reconnects a single connection by itself either. A reconnect sends
the `listen()` subscriptions again and then emits `reconnect`. The pool's `listen()` connection
uses the same mechanism, with a 500 ms delay when there is no hook.

## Testing the gateway

The driver's whole suite runs through the proxy in several modes, each a script in
`package.json` over `support/test-gateway.mjs`: `test:gateway` and `test:gateway:tls` through
`[[upstream]]`, `test:gateway:agent` through an agent with no upstream, `test:gateway:token` with
token logins through the validator module, `test:gateway:access` with the WebSocket tests logged in
as the plain role `postgrejs_test_access` with a token the proxy made and no password, and
`test:gateway:extension` through the extension's worker. CI runs every mode in
`gateway-test.yml` when the gateway changes, and the plain one in `test.yml` when the driver does.

- **Proof that a token was used.** A token login that fails falls back to the password without the
  client noticing, so a passing suite alone would not show that any login used its token. In the
  token modes the proxy logs at `debug`, where it names a login that took the token route, and the
  WebSocket tests that join a session (a pool's second connection, a second connection with the
  first one's token, a reconnect) check that each did and that none fell back. In the other modes
  they check that none used it.
- **`localhost`.** Node tries `::1` first, which is the token route in these setups, so a connection
  the suite makes to `localhost` would meet the `oauth` line. The token modes start the suite with
  `--dns-result-order=ipv4first`, and in CI the `oauth` line goes in only for the last steps.
- **The extension mode** has the relay point the worker at the proxy with `ALTER SYSTEM` and
  `pg_reload_conf()`, and set it back at the end, so `PGUSER` must be a superuser. The worker relays
  over TCP (`backend_address`), so `pg_hba.conf` still asks the MD5 and SCRAM test users for their
  passwords.
- **On a Mac** the token, access and extension modes cannot run against a server in Docker Desktop,
  which cannot pass a Unix socket between the host and a container. `gateway/validator/docker-test.sh`
  and `gateway/validator/docker-suite.sh` run the module's Rust tests and the token or access suite
  in one throwaway Linux container, and `gateway/crates/extension/docker-test.sh` and
  `docker-suite.sh` do the same for the extension.

## postgrejs in the browser

Done in #124, #125 and #126, on `dev` for 3.17.0.

- **The socket.** `src/protocol/websocket-socket.ts` meets the same structural `ClientSocket`
  contract as `net.Socket` and `WorkerdSocket` (`src/protocol/pg-socket.ts`), and `PgSocket` picks it for a `ws://` or `wss://` host
  (`isWebSocketHost()` in `src/util/connection-config.ts`). The protocol code above it did not
  change. TLS options are refused with such a host, since TLS to PostgreSQL cannot be negotiated
  through the relay; `wss://` is the encryption.
- **The build.** `browser/build.mjs` bundles `src/` with esbuild, and `browser/shims/` stands in for
  each Node module. The package's `browser` export condition points at the result. `workerd` comes
  before `browser` in `exports`, because Cloudflare's bundler asks for both.
- **Authentication.** SCRAM runs on WebCrypto (`crypto.subtle`) on every runtime, Node included,
  and the SASL exchange awaits it. MD5 uses a JavaScript implementation in the browser build. No
  channel binding is offered over a relay.
- **Checked.** In Chrome 156 against PostgreSQL 18 through a relay, and in CI on Node with
  PostgreSQL 12, 16 and 18, where the browser bundle logs in with SCRAM and with MD5.

### Measured on 2026-11-29, before the build existed

Kept as the record of what it took.

The driver was bundled from `src/` with esbuild for `platform: 'browser'`, loaded in Chromium, and
connected to PostgreSQL 18.6 through a thirteen-line Node relay that copies WebSocket frames to TCP
unchanged. The server trusted local connections, so authentication was not exercised.

**What a browser lacks.** Bundled without help, seventeen imports fail to resolve. In the driver:
`crypto` (SASL and MD5), `net`, `tls` and `path` (`pg-socket.ts`), `stream` (COPY streams and large
objects), `os` (`totalmem()` for the buffer ceiling), `events`, `perf_hooks` and
`diagnostics_channel`, plus `cloudflare:sockets`. In dependencies: `events` (lightning-pool,
node-events-async), `os` (`cpus()` in power-tasks) and `buffer` (`@jsopen/objects`). The driver
also uses the `Buffer` global throughout - 82 files under `src/` name it, with 322 calls to its
`read`/`write` integer and float methods and 67 to `toString` with an encoding.

**What it took.** None of that needed rewriting. The `buffer`, `events`, `readable-stream` and
`path-browserify` packages stand in for their Node modules; `os`, `perf_hooks` and
`diagnostics_channel` are a few lines each (no memory figure, `globalThis.performance`, channels
with no subscribers); and `net.Socket` is a thirty-line class over `WebSocket` with just the surface
`PgSocket` uses. `Buffer` and a minimal `process` are injected as globals.

**What ran.** Connect, a simple query, a binary round trip of `int4`, `float8`, `numeric`, Unicode
`text`, `bytea`, `jsonb`, `int4[]`, `timestamptz`, `uuid` and `interval` through the extended
protocol, 1000 rows, a transaction with a prepared statement executed 50 times, a cursor over 250
rows, a server error arriving as a `DatabaseError` with its SQLSTATE and the connection staying
usable after it, `LISTEN`/`NOTIFY`, and close. All passed. The protocol code did not change.

**Size.** 369 KB minified, 109 KB gzipped. The driver's own code is 199 KB of it, `readable-stream`
78 KB and `buffer` 25 KB; `readable-stream` is needed only by COPY and large objects, so it can be
loaded on demand later.

**What was left then** was authentication - SCRAM used Node's synchronous `crypto`, and MD5 has no
WebCrypto equivalent - and turning the shims into a real build with the WebSocket socket as a
supported option. Both are done (see above).

### What the shipped build differs in

- **Size.** 383 KB minified and 114 KB gzipped. esbuild's `minify` runs with `keepNames`, so
  `Connection` and `DatabaseError` keep their names in a browser console.
- **The Workers socket** is replaced by a stub through an esbuild plugin, so the bundle has no
  `import(` left for a consumer's bundler to resolve. Minifying strips the `webpackIgnore` and
  `@vite-ignore` comments that kept it out before.
- **`readable-stream`** is still bundled whole. Loading it only when COPY or a large object needs
  it has not been done.
- **Other runtimes.** CI runs the WebSocket tests on Node and Bun. Deno and edge runtimes other
  than Cloudflare Workers have not been tried.

## Rust for the gateway

The proxy and the agent are written in Rust and ship as single static binaries.

- **pgrx** is what decides it. The agent's extension form needs a language that can live inside a
  PostgreSQL backend. With Rust the binary and the extension share their core. Go cannot: its
  runtime starts threads of its own inside a process that is not thread-safe and handles errors
  with `setjmp`/`longjmp`, so the extension would have to be written again in C.
- No garbage collector, so memory per connection stays small and latency has no collection pauses -
  this matters for many long-lived WebSockets.
- A static binary for the musl target with rustls, no OpenSSL, depends on nothing on the host and
  runs in a `FROM scratch` container.
- The libraries exist: tokio, `fastwebsockets`, rustls, `tokio-postgres` (which also listens for
  notifications) and `jsonwebtoken` with EdDSA.

The costs are a steeper learning curve than Go, slower builds, and a team that otherwise writes
TypeScript. Without the extension, Go would have been a reasonable and simpler choice.

### Layout

```
packages/postgrejs/        the driver, with the browser build and the WebSocket socket
gateway/                   Rust workspace, outside pnpm-workspace.yaml
  crates/protocol/         tunnel protocol and token types, shared
  crates/core/             relay and session logic
  crates/proxy/            binary postgrejs-gateway
  crates/agent/            binary postgrejs-agent
  crates/extension/        pgrx extension: the agent inside PostgreSQL
```

### Tooling

rman 2.47.0 and later (panates/rman#81) versions, lints, builds and checks the dependencies of a
Cargo workspace. The workspace was first versioned in lockstep with the npm packages; since rman
2.48.0 it is a version group of its own (see Versioning below).

- The root `.rmanrc.yml` keeps `extends: '@panates/rman-preset'`, adds the `rman:node` and
  `rman:cargo` presets - with the `rman:` prefix, since a bare `cargo` is read as an npm package -
  and lists `packages: [gateway]`.
- The `run` scripts (`lint`, `format`, `build`, `clean`) come from `@panates/rman-preset` 2.3.1's
  `[platform:cargo]` block, since rman adds none by default. Until 2.3.1 they sat in
  `gateway/.rmanrc.yml`; lint also builds the docs with `-D warnings`, because rustdoc's own lints
  run only there.
- The crates take their version from `[workspace.package]` with `version.workspace = true`.
- `deps.minAge` stays unset: the crates.io index has no publish dates, so it would hold every crate
  back.
- `gateway/Cargo.lock` is committed and `target/` and `gateway/dist/` are ignored.

Release binaries come from the shared workflow
`panates/github-actions/.github/workflows/rust-binaries.yaml@v3`, called from
`.github/workflows/gateway-build.yml`, which also builds the container images, the validator module
and the extension, and attaches them to the gateway's GitHub Release. It builds from the
`gateway-v*` tag on native runners for linux musl x86_64 and aarch64, macOS on Apple silicon and
Windows MSVC. `release.yml` calls it after `release`, and the release build itself runs
`rman build --ignore gateway`, since gateway-build.yml builds the workspace anyway.
`gateway-release.yml` calls it by hand to rebuild a release, and as a dry run on every push that
changes the release workflows.

**Windows services.** Decided by Eray on 2026-12-07, before the first release: the binaries run as
Windows services themselves, rather than under a wrapper such as WinSW or NSSM, or with no service
at all and a note in the docs. `--service` hands the process to the Service Control Manager
(`windows-service` crate, core's `service.rs`). Stop and Shutdown stop it as Ctrl-C does, and
ParamChange reloads it as `SIGHUP` does. A failed start ends with service-specific error 1.
`gateway/install.ps1 -Service` registers both, each as its own virtual account
(`NT SERVICE\<name>`), started delayed after boot and restarted after a failure, the failure flag
included so that an exit with an error counts. It closes `%ProgramData%\postgrejs` to everyone but
SYSTEM, the Administrators and those accounts, which is what stands in for the permission check
the binaries skip on Windows.

A service has no standard error, so it logs to `%ProgramData%\postgrejs\logs\<binary>.log`, renamed
aside past 10 MiB with four old files kept. The Event Log lost: without a message table compiled
into the binary, Event Viewer puts "the description for Event ID 0 cannot be found" before every
line. The path is fixed rather than a setting until someone needs another. CI's `gateway-windows`
job installs and runs both services with `gateway/test-install.ps1` under Windows PowerShell 5.1;
nothing else has run them.

Checked before the first such release on 2026-12-03: `rman version`, run in a scratch clone, wrote
the new version to `[workspace.package]` and to both crates' entries in `Cargo.lock`, and the
binary built with `--locked` reported it. A linux musl build with rustls on ring, made in the
`rust:1` container, came out statically linked at 2.2 MB.

### Versioning

Settled before the first gateway release: the gateway has a version line of its own, starting at
1.0.0 and tagged `gateway-v1.0.0`, beside the driver's `v*`. Built on 2026-12-07.

- `gateway/.rmanrc.yml` sets `group: gateway` and `changelog.tagPattern: 'gateway-v*'`; the root
  sets `tagPattern: 'v*'` for every other package, so the driver's changelog does not take a
  gateway tag as its own previous release.
- `githubRelease.perGroup` gives each group its own GitHub Release, and `latest: default` keeps the
  driver's marked latest. `gateway/install.sh` therefore asks the API for the newest `gateway-v*`
  release instead of reading `/releases/latest`.
- `rman version` makes one release commit per group, so the branch's tip carries one group's tag
  only. release.yml gates the gateway on `node-release`'s `groups` output and passes the tag it
  names; `released` counts npm publishes and cannot gate it.
- The crates start at `0.0.0` and the commit that set it carries `Release-As: major`, measured in a
  scratch clone to give exactly 1.0.0. Setting 1.0.0 by hand gave 1.1.0, because the gateway's
  history has `feat` commits since. The footer must sit on a commit that touches `gateway/`: on a
  root-only commit it counts for every package, and the driver would have gone to 4.0.0.
- rman stamps the version into the `org.opencontainers.image.version` label of
  `gateway/Dockerfile` too, so the label is a literal rather than a build argument.
- Assets and image tags are named after the version: `postgrejs-gateway-1.0.0-<target>.tar.gz`,
  `postgrejs_gateway-1.0.0-pg18-<arch>-linux-gnu.tar.gz`, `panates/postgrejs-gateway:1.0.0`.
- The images go to Docker Hub under `panates`, where the company's other images are, and no
  longer to ghcr.io (decided by Eray on 2026-12-07). The login reads the organization secrets
  `DOCKERHUB_USERNAME` and `DOCKERHUB_TOKEN`; the namespace is written in the workflow, because a
  secret is masked wherever it appears in a log.

An npm wrapper that installs the right binary through per-platform `optionalDependencies`, as
esbuild does, can come later and needs nothing new from rman.

## Phases

The gateway was built in seven phases, and commit messages and code comments still name them. Each
phase had a page of its own here, with its design, the order of its steps and what each step
settled; what still holds of them is in the sections above, and the pages themselves are in git
history up to `fbffdbb`.

1. postgrejs in the browser: "postgrejs in the browser".
2. The proxy in classic mode, with `wss` and the `Origin` check: "The relay", "Origin".
3. Sessions and tokens (designed on 2026-12-04): "Reading the startup", "The gateway token",
   "The session store", "Revocation", "The client contract".
4. The agent and the tunnel (2026-12-05): "The agent" up to "Roles locked in PostgreSQL, through
   the agent", and "Several proxies from the start".
5. The PostgreSQL 18 `oauth` validator (2026-12-05): "Token logins on PostgreSQL 18".
6. The agent as a pgrx extension (2026-12-06): "The agent inside PostgreSQL", and the shared table
   under "Token logins on PostgreSQL 18".
7. Access tokens (2026-12-07): "Access tokens".

## Still open

Who issues the certificates and how they rotate, the limits at the proxy, and its metrics and
health checks were settled on 2026-12-06: see [gateway-config.md](gateway-config.md#certificates)
and [gateway-config.md](gateway-config.md#metrics).

The product's name was settled the same day: it stays postgrejs gateway, with its parts
`postgrejs-gateway`, `postgrejs-agent` and the extension `postgrejs_agent`. Only postgrejs speaks
its subprotocol, so a name of its own would promise a product that stands apart from the driver,
which it does not. A protocol opened to other clients would be the time to look again.

Left for later, each waiting for someone to need it: routing read-only sessions to replicas, the
registration keys and the proxy's access tokens in the state database, and the extension for
PostgreSQL majors other than 18.
