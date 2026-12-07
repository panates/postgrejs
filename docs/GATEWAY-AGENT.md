# postgrejs-agent

`postgrejs-agent` lets [postgrejs-gateway](GATEWAY.md) reach a PostgreSQL server that takes no
connections from outside. [GATEWAY-INSTALL.md](GATEWAY-INSTALL.md) installs the binary and its
systemd or Windows service.

## Agents: a server the proxy cannot reach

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
  do ([GATEWAY.md](GATEWAY.md#tls-to-the-state-database-and-monitor-urls)), with `--monitor-ca-file` for the certificates to check the server's against.
- `--config` takes a file instead, with the same names, as `postgrejs-agent --print-config` shows.
  Its variables start with `PGAGENT_`.

Through an agent, the proxy relays a login only when the server asks for SCRAM (or, on the token
route, `OAUTHBEARER`), so the agent sees an exchange that never reveals the password. When the
server asks for the password in cleartext or for an MD5 hash of it, or for GSSAPI or SSPI, the
proxy refuses the login with `28000` and logs `method_refused`; the browser never sees the
request. Give the roles that log in through an agent a SCRAM password (`password_encryption =
scram-sha-256`, the default since PostgreSQL 14) and `scram-sha-256` in `pg_hba.conf`.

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

## Token logins on PostgreSQL 18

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

The module, `postgrejs_gateway`, is attached to each gateway release for PostgreSQL 18 on Linux,
`x86_64` and `aarch64`, as `postgrejs_gateway-<version>-pg18-<arch>-linux-gnu.tar.gz` with a
`.sha256` beside it. Copy `postgrejs_gateway.so` into the server's
`pg_config --pkglibdir`. To build it instead, from `gateway/validator/` in the repository, with
the server's headers and those of OpenSSL and Kerberos installed (`postgresql-server-dev-18`,
`libssl-dev` and `libkrb5-dev` on Debian and Ubuntu):

```bash
make PG_CONFIG=/usr/lib/postgresql/18/bin/pg_config
```

```bash
sudo make install PG_CONFIG=/usr/lib/postgresql/18/bin/pg_config
```

Then load it in `postgresql.conf` and reload the server. None of these settings needs a restart:

```
oauth_validator_libraries = 'postgrejs_gateway'
postgrejs_gateway.agent_socket = '/run/postgrejs-agent/validator.sock'
postgrejs_gateway.agent_uid = 998
```

The module believes an answer at the socket only from a process of the user
`postgrejs_gateway.agent_uid` names, which `id -u postgrejs` prints for the user `install.sh`
creates; without it, only from the server's own user. Anyone else who binds the path while the
agent is stopped could otherwise let any ticket in. Keep the socket out of `/tmp` all the same.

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

The first login can do without the password too, with an
[access token](GATEWAY-SESSIONS.md#logging-in-with-an-access-token) in its place. Such a login
takes the same token route. Before the agent keeps its ticket, it checks the token's role through
its monitor URL and refuses a superuser, a role with `REPLICATION` or `BYPASSRLS`, and any role
that can become one; the list is in
[GATEWAY-SESSIONS.md](GATEWAY-SESSIONS.md#the-roles-a-token-may-not-become). An agent tells the
proxies that it checks, and the proxies send access token logins only to an agent that does; every
released agent, from 1.0.0 on, does.

## The agent inside PostgreSQL

On PostgreSQL 18 on Linux, the agent can also run inside the server, as a background worker of
the `postgrejs_agent` extension. The postmaster starts it with the server, starts it again five
seconds after it fails, and stops it with the server, so there is no service to install. Token
logins need no socket either: the worker keeps its tickets in shared memory, and the extension's
own validator reads them in the backend that is logging in. The worker runs the same code as
`postgrejs-agent` and the proxy treats it the same way.

It has two costs. The library must be in `shared_preload_libraries`, which takes a restart of the
server, and a managed PostgreSQL service does not let you load it at all. The binary stays the
choice there. Run one or the other for a server, never both.

The extension is attached to each gateway release for Linux `x86_64` and `aarch64`, as
`postgrejs_agent-<version>-pg18-<arch>-linux-gnu.tar.gz` with a `.sha256`. Copy `postgrejs_agent.so`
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
