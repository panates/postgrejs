# Gateway phase 6: the agent inside PostgreSQL

Status: decided on 2026-12-06 and built on `dev`. This page fills in the sixth item of the phase list in
[gateway.md](gateway.md), and the sentence in its "The agent" section that calls the extension "a
packaging choice, not a second implementation". As in the earlier phase pages, each section first
describes the problem and then what is proposed and why. The list at the end records the
decisions themselves.

## What phase 6 delivers, and what it does not

Since phase 4 the agent is a process of its own beside PostgreSQL. Someone has to install it,
start it with the server, restart it when it dies and stop it before an upgrade. Since phase 5 a
token login also crosses a Unix socket between the validator module and that process, with a
group, a user id and a two-second timeout to configure.

Phase 6 puts the same agent inside PostgreSQL as a background worker. The postmaster starts it,
restarts it when it crashes and stops it with the server. The tickets live in shared memory, so a
token login asks no other process. The settings go in `postgresql.conf` next to the rest of the
server's.

What phase 6 does not cover:

- **Replacing the standalone agent.** The extension needs `shared_preload_libraries` and therefore
  a restart, and a managed service does not load it at all. The binary stays the default and
  stays supported. An operator picks one or the other for a server, never both.
- **Servers before PostgreSQL 18, to begin with.** pgrx 0.20 builds for 15 to 19, and the relay
  itself needs nothing from 18. But token logins need 18, and every major is another build, another
  CI job and another release archive. Phase 6 builds for 18; other majors follow when someone asks.
- **SQL objects.** The worker and the validator need no `CREATE EXTENSION`. A status view can
  come later.
- **A second implementation.** The worker runs the agent crate's own `run`, the code the binary
  runs. The extension supplies what the binary takes from the operating system: its settings, its
  signals, its log and its ticket table.

## The name, and the C module

Phase 5 shipped `postgrejs_gateway`, the validator module that asks a standalone agent. The
extension contains a validator too, one that reads shared memory instead.

Proposed: the extension is a library of its own, `postgrejs_agent`. It is the agent, and
`pg_hba.conf` names it with `validator=postgrejs_agent`. The C module stays as it is, for the
standalone agent. Giving both the same name would make one name mean two different setups: one
needs a socket and a process, the other a preload and a restart. An operator who moves from one to
the other changes two lines and keeps the other `pg_hba.conf` lines.

## A tokio runtime inside a PostgreSQL process

PostgreSQL is not thread-safe. It answers its signals with handlers that set flags and its latch,
and it reports errors by `longjmp`. Three things follow for a worker that runs tokio.

**Threads.** A multi-threaded runtime starts worker threads inside the process. A thread that
never calls into PostgreSQL does no harm by itself, except that the kernel may deliver one of the
postmaster's signals to it, and PostgreSQL's handler would then run on a thread it knows nothing
about. Proposed: a `current_thread` runtime on the worker's own thread, so every task runs there.
tokio still starts threads for blocking work: name lookups through `getaddrinfo`, and file reads
through `tokio::fs`. The worker blocks every signal before it builds the runtime and unblocks them
afterwards on its own thread only, so those threads inherit a mask that keeps signals away. pgrx
panics when a thread other than the main one calls into PostgreSQL, so a mistake there shows up in
the tests and does not corrupt anything.

One thread means one core for every byte the agent relays. The standalone agent uses tokio's
multi-threaded runtime. Whether one core is enough is a measurement for step 2. If it is not, the
same signal mask makes a multi-threaded runtime possible: no worker thread would ever receive a
signal or call into PostgreSQL.

**Signals.** The binary listens for `SIGHUP` and `SIGTERM` through `tokio::signal`, which installs
handlers of its own. Inside PostgreSQL those would replace the postmaster's. Proposed: the worker
keeps PostgreSQL's handlers, the ones pgrx's `BackgroundWorker::attach_signal_handlers` installs,
and a task on the runtime looks at their flags every 100 ms. On `SIGHUP` the worker calls
`ProcessConfigFile`, as every PostgreSQL process does on a reload, and hands the agent its new
settings, as the binary's reload does. `SIGTERM` stops the agent the way the binary's shutdown does: the
worker drops the agent's future and then the runtime with every task on it, which closes the
tunnels. The proxies see them end, as they do when the binary stops. The same task checks that the postmaster is
still alive and stops the worker when it is not.

**Errors.** A Rust panic in a task becomes a PostgreSQL `ERROR` when it reaches pgrx's guard, and
an `ERROR` in a background worker ends the worker. Proposed: `bgw_restart_time` of 5 seconds, so
the postmaster starts the worker again, as systemd restarts the binary today. The proxies see the
tunnel drop and the agent register again.

## Shared memory and the validator

In phase 5 the agent keeps its tickets in a `HashMap`, and the module asks for one over a socket.
Inside PostgreSQL the worker and every backend can see the same shared memory, which is only handed
out at server start, to libraries in `shared_preload_libraries`.

Proposed: a fixed-size ticket table in shared memory behind an `LWLock`. The worker inserts each
ticket when it reads it from a `StartupMessage`. The validator, running in the backend that is
logging in, takes it out under the lock and compares the role, the database and the expiry, as the
agent's `take` does now. Each entry has a fixed shape: the ticket is 43 bytes, a name at most 63
(`NAMEDATALEN`), the session id 36, plus a timestamp, about 220 bytes in all.
`postgrejs_agent.max_tickets`, a setting read at start, sizes the table. The default is 1024, about
220 kB. A full table refuses the new ticket. The proxy's login then falls back to SCRAM as for any
failed token login, and the worker logs it.

This drops the validator's socket, its group, its user id and its two-second wait. It also drops
the one way a local process could talk to the agent. The agent's `Tickets` becomes a trait with two
implementations: the `HashMap` for the binary, and the shared table for the extension.

## Settings

The binary reads flags, `PGAGENT_*` variables and a TOML file. Inside PostgreSQL the place for
settings is `postgresql.conf`.

Proposed: one setting per field of the agent's `Settings`, under `postgrejs_agent.`:
`gateway`, `key_file`, `ca_file`, `databases`, `monitor_url`, `backend_socket` or
`backend_address`, `token_socket` or `token_address`. Most are `PGC_SIGHUP`, so a reload applies
them the way the binary's `SIGHUP` does, with the same rules about which changes need a restart.
`max_tickets` is `PGC_POSTMASTER`, since it sizes shared memory. All of them are
`GUC_SUPERUSER_ONLY`, so a role without privileges cannot read where the agent connects.

The key itself is never a setting. A setting can be read by a superuser from any session, and
`ALTER SYSTEM` writes it to `postgresql.auto.conf`. Proposed: only `key_file`, a file readable by
the server's OS user, as the binary's `--key-file` is.

Two defaults differ from the binary's, because the extension knows where it runs:

- `backend_socket` defaults to the first entry of `unix_socket_directories`, and the port to the
  server's own.
- `monitor_url` defaults to that socket as the role `postgres`. On Debian and Ubuntu, `peer`
  lets the server's OS user in as that role without a password. Elsewhere the operator sets it.

The worker still reaches its own server the way the binary does: every relayed login is an
ordinary backend opened over the socket, and the monitor uses `tokio-postgres`. Calling
PostgreSQL's executor from the worker through SPI would save the monitor's one connection. It
would also mean a transaction on the worker's thread, interleaved with the relay. Reusing the
binary's code is worth more than that connection.

## The log

The agent logs through `postgrejs_gateway_core::log`, which writes text or JSON lines to standard
error. A background worker's standard error goes to the server log only when `logging_collector`
is on, and then without PostgreSQL's prefix.

Proposed: the log module gets a sink that the extension sets to `ereport(LOG)`, at the level each
event carries, with the event's name in the message. Since every task runs on the worker's own
thread, the sink is always called from there. Lines then reach `log_destination`, CSV and JSON logs
included, with the server's prefix.

## Starting

The worker is registered from `_PG_init` when the library is in `shared_preload_libraries`, with
`BGWORKER_SHMEM_ACCESS` only. It needs no database connection of its own. It starts at
`BgWorkerStart_ConsistentState`, so it runs on a hot standby as well as on a primary. The
standalone agent registers replicas too, and the proxy routes logins to primaries only.

A library that is loaded later, by `oauth_validator_libraries` alone, registers no worker and has no
shared memory, and does not define `max_tickets`: PostgreSQL ends a backend that defines a
server-start setting after the server has started, and the first version did, so every token login
on such a server failed with FATAL. Its validator refuses every ticket and logs that the library
must be in `shared_preload_libraries`.

## The workspace

pgrx builds against a `pg_config`, which `cargo pgrx init` records or `PGRX_PG_CONFIG_PATH`
names. A plain `cargo build --workspace` on a machine without one would fail, and so would the Windows build of the binaries.

Proposed: `crates/extension` is a member of the workspace but not one of its `default-members`.
Plain `cargo build`, `cargo test` and the release's binaries leave it out. `rman run lint` lints the
default members. A CI job of its own installs `cargo-pgrx` and points it at PGDG's
`/usr/lib/postgresql/18/bin/pg_config`, so it does not compile PostgreSQL. That job lints, builds
and tests the extension. The crate builds with pgrx's `no-schema-generation` feature, since it has no
SQL.

## Tests

The worker's behaviour has to be seen in a real server: that it starts, registers with a proxy,
relays, reloads, and gives tickets to the validator through shared memory.

Proposed:

- **Rust integration tests** against PostgreSQL 18 with the extension preloaded. A test starts a
  proxy in its own process, writes the key file, points the worker at the proxy with `ALTER SYSTEM`
  and `pg_reload_conf()`, and waits for it to register. That covers the reload path at the same
  time. The cases: a relayed login, a token login through shared memory, a full ticket table, a
  reload that changes the gateway, a worker killed with `SIGKILL` and started again, and a server
  shutdown that closes the tunnels.
- **`pnpm run test:gateway:extension`**, the driver's suite through the proxy and the worker, with
  token logins on, like `test:gateway:token`.
- **On a Mac**, a throwaway Linux container again, as for the module in phase 5.

## Distribution

Proposed: as for the module in phase 5. The release builds the extension for PostgreSQL 18 on
Linux, `x86_64` and `aarch64`, on Ubuntu 22.04 for an old glibc. Each archive holds
`postgrejs_agent.so` and gets a `.sha256`. The library needs nothing beyond what every Linux
system has, so the archive needs no packages beside the server. Building it from source needs the server's headers
and libclang, and `docs/BROWSER.md` says how.

## Set aside

- **The extension as the only agent.** It needs a restart and a server that loads extensions,
  which is why the binary exists.
- **Writing the extension in C,** as the phase 5 module was. It would be the second implementation
  gateway.md rules out: the tunnel, yamux, rustls and the registration all over again.
- **One library for both validators,** switching between socket and shared memory by a setting.
  One name for two setups, and the C module would grow a Rust dependency or the extension a
  socket client.
- **The monitor through SPI.** See "Settings".

## Order of work

Each step is one commit after the user approves it, as in the earlier phases.

1. The agent crate gives up what only a process can do: `Tickets` becomes a trait, the log gets
   a sink, and starting, reloading and stopping take their triggers from the caller rather than
   from `tokio::signal`. The binary behaves exactly as before, and its tests show it.
2. `crates/extension`: the worker, the settings, the signal mask and the runtime, relaying through
   a proxy. The CI job, the container script, and a first measurement of one core against the
   binary.
3. The ticket table in shared memory and the validator that reads it.
4. `pnpm run test:gateway:extension`.
5. The release, `docs/BROWSER.md` and gateway.md.

## Built so far

Step 1 readies the agent crate. What it settled:

- **`TicketStore`** is the trait the agent keeps its tickets behind: `insert`, `take` and `len`.
  The standalone agent's `Tickets` implements it in its own memory, and the validator socket
  serves any implementation. `Agent::with_tickets` takes the store; `Agent::new` gives it a
  `Tickets`, as before. A test runs a login through an agent with a store of its own.
- **The log's sink.** `postgrejs_gateway_core::log::set_sink` sends every line to a function in
  place of standard error, with its level and event name. It can be set once per process, which is
  all the extension needs, and costs the binary one load of a `OnceLock` per line.
- **Reloading** is `Agent::reload(current, next)`, moved out of the binary's `main`. It applies
  the key and the log level and logs every other change as needing a restart, as before. The
  binary still reads `SIGHUP` and the settings itself and hands them over.
- **Stopping** needed nothing new. The binary already stops by dropping `run`'s future when a
  signal comes, and the extension will do the same with the runtime around it.

Step 2 builds `crates/extension`, the library `postgrejs_agent`. Where it differs from the
proposals above, and what it found:

- **Building.** pgrx needs no `cargo pgrx init`. With `PGRX_PG_CONFIG_PATH` pointing at PGDG's
  `pg_config` and libclang installed, a plain `cargo build -p postgrejs-agent-extension` builds it.
  The CI job `gateway-extension` does that, lints the crate, preloads it into PostgreSQL 18 and
  runs the tests. `rman run lint` and the gateway job's `cargo test` now cover the default
  members only, since `--workspace` would take the extension in.
- **The log.** Each line goes to `ereport` with a `postgrejs-agent: ` prefix and without the event
  name. Errors and warnings become `WARNING`, because an `ERROR` would end the worker. Info becomes
  `LOG` and debug `DEBUG1`. The agent logs at debug when `log_min_messages` is `debug1` or lower,
  and follows that setting on a reload. A line from a thread other than the worker's goes to
  standard error.
- **A change that needs a restart restarts the worker.** The binary only warns about one. The
  worker drops its runtime and exits with code 1, and the postmaster starts it again five seconds
  later with the new settings. A reload whose settings have errors changes nothing, as in the
  binary. A worker whose settings have errors from the start waits for a reload that fixes them.
- **`monitor_url`** defaults to the socket as the server's OS user, read with `getpwuid`, rather
  than as `postgres`. That is the role `peer` maps to. On Debian and Ubuntu it is `postgres` anyway.
- **The worker is not in `pg_stat_activity`**, since it opens no database connection. It
  registers as `<host>/postgresql-<pid>`, so the proxy's log names the process.
- **The tests** are `crates/agent/tests/extension.rs`, run by `crates/extension/docker-test.sh` on
  a Mac. They cover registering, a relayed login over the server's own socket, a new key read on a
  reload without a restart, a reload with errors, a new gateway that restarts the worker, and a
  worker killed with `SIGKILL`, after which the postmaster restarts the server and the worker
  registers again. A server shutdown was checked by hand: the tunnel ended 117 ms after
  `pg_ctlcluster stop -m fast`.
- **The errors name the settings.** The agent crate checks the worker's settings as it checks the
  binary's flags. With `Args.extension` set, a missing setting is reported as "no gateway: set
  `postgrejs_agent.gateway`" instead of "pass --gateway", and a reload that needs a restart names
  the changed `postgrejs_agent.*` settings.

**One core is enough.** Measured on 2026-12-06 in one Linux container (Docker Desktop, 8 cores,
aarch64), with PostgreSQL 18.7, a proxy and its clients in one test process, and the agent pinned to
one core with `taskset`, except the last row:

| Agent | 32 clients, `select 1` | 8 clients, 20 MB results |
| --- | --- | --- |
| Extension, one thread | 135,000 queries/s, 0.79 cores | 2.24 GB/s, 0.99 cores |
| Binary on one core | 135,000 queries/s, 0.89 cores | 2.21 GB/s, 0.98 cores |
| Binary on 8 cores | 127,000 queries/s, 1.33 cores | 2.33 GB/s, 1.72 cores |

With small queries the agent is not the limit: the binary with every core is no faster. With large
results one core relays 2.2 GB/s, and seven more add 5 %. The worker stays on `current_thread`.
The load tool is not in the repository.

Step 3 adds the ticket table and the validator that reads it. What it settled:

- **The table's rules live in the agent crate**, in `postgrejs_agent::slots`: a slice of entries
  of one fixed shape (240 bytes), with `insert`, `take` and `count` taking the time as an
  argument. They are the rules of the binary's `Tickets`, with the same refusals in the same
  words, and unit tests check them on any machine. The extension adds only the memory, the lock
  and the clock: `ShmemInitStruct` sized from `max_tickets`, one named `LWLock`, and
  `GetCurrentTimestamp`. pgrx's `PgLwLock` was not used, because it fixes the size when the
  crate is compiled.
- **A dropped ticket.** A full table, or a name longer than 63 bytes, drops the ticket with a
  warning in the log. The login it was for is then refused like any unknown ticket, and the
  proxy falls back to the password.
- **The validator** is in the same library, so `pg_hba.conf` says `validator=postgrejs_agent`
  and `oauth_validator_libraries` names it too. pgrx has no bindings for `libpq/oauth.h`, so its
  four types are restated in Rust. The database of the login is only in `Port`, which pgrx
  declares opaque. The start of `Port` is restated as far as `database_name`, and the build
  checks its offset against 384, measured with `offsetof` against the 18.7 headers on 64-bit
  Linux. A refusal goes to the server log only, as `LOG_SERVER_ONLY`, with the role, the
  database and the reason.
- **Settings.** `postgrejs_agent.token_socket` or `token_address` turns token logins on.
  Changing it restarts the worker, as the binary needs a restart for it. `postgrejs_agent.max_tickets` defaults
  to 1024 entries, 240 kB, and is read at server start. `config::load` takes a token route
  without a validator socket when the caller says its validator is built in.
- **Tested** end to end: a login through the proxy comes back with a token, the next presents
  it, the worker puts the ticket in the table, and the backend's validator takes it out and lets
  the login in as `oauth:postgrejs-gateway:<session>`. A ticket the table does not hold is
  refused with 28000. A full table is tested with `max_tickets = 16`, filled with token logins
  to a database that `pg_hba.conf` rejects on the token route, so that no backend takes their
  tickets: the next ticket is dropped and its login goes through the usual route, until the
  tickets expire. A second server, on port 5433, loads the library through
  `oauth_validator_libraries` alone, and refuses a ticket with the reason in its log. That test
  found the FATAL described under "Starting".

Step 4 runs the driver's suite through the worker: `pnpm run test:gateway:extension`.

- **The relay sets the worker up.** `ws-relay.ts` starts the proxy, writes the agent's key to a
  file the server's OS user can read, and points the worker at the proxy with `ALTER SYSTEM` and
  `pg_reload_conf()`. It sets the worker's settings back when it closes. The worker relays over
  TCP to `PGHOST`, with `backend_address`, as the binary agent does in `--agent`, so that
  `pg_hba.conf` still asks the MD5 and SCRAM test users for their passwords. `PGUSER` must be a
  superuser.
- **Token logins are always on**, through `PGGATEWAY_TEST_TOKEN_ROUTE` and the extension's own
  validator. The WebSocket tests then check that every login that joined a session reached the
  server with its token, as under `test:gateway:token`.
- **In CI** the gateway job runs it last, after `test:gateway:token`. It builds the extension,
  preloads it, and changes the `::1` line of `pg_hba.conf` to `validator=postgrejs_agent`. The
  extension's own job builds it as well, for clippy and the Rust tests, because the suite needs
  the gateway job's database.
- **On a Mac**, `gateway/crates/extension/docker-suite.sh` sets up the same server in a container,
  installs Node 22 and the packages there, and runs the suite. On 2026-12-06: 2417 passing and 2
  pending.

Step 5 releases the extension and documents it.

- **The release** gets an `extension` job beside the validator module's, for `x86_64` and
  `aarch64` on Ubuntu 22.04. It attaches `postgrejs_agent-<version>-pg18-<arch>-linux-gnu.tar.gz`
  with a `.sha256`. Built that way on arm64 on 2026-12-06, the library is 3.3 MB, needs `libc`,
  `libm` and `libgcc_s` and nothing past `GLIBC_2.34`, so it runs on Ubuntu 22.04, Debian 12,
  RHEL 9 and later, but not on Debian 11. It loaded into PGDG's PostgreSQL 18 on Ubuntu 22.04,
  and the worker started.
- **`docs/BROWSER.md`** has a section on the extension: when to choose it over the binary, how to
  install or build it, every setting and its default, what a reload does, token logins with its
  own validator, and where it logs.
- **gateway.md** marks phase 6 done and says how tickets reach the validator in both forms.

## Decided

The user accepted every proposal on this page on 2026-12-06:

1. **Name:** the extension is `postgrejs_agent`, and the phase 5 C module stays as it is for the
   standalone agent.
2. **PostgreSQL 18 only** to begin with, though pgrx would build for 15 to 19.
3. **Runtime:** tokio `current_thread` on the worker's thread, with signals blocked in every
   other thread. Multi-threaded only if the measurement in step 2 asks for it.
4. **Signals:** PostgreSQL's own handlers, read by a task every 100 ms. No `tokio::signal` in
   the extension.
5. **Tickets** in a fixed-size shared table, sized by `postgrejs_agent.max_tickets` (default 1024),
   read directly by the validator.
6. **Settings** in `postgresql.conf` under `postgrejs_agent.`, reloadable and superuser-only, the
   key only through `key_file`, and defaults taken from the server itself.
7. **The log** through `ereport(LOG)`.
8. **The workspace:** a member outside `default-members`, with a CI job of its own on PGDG's
   `pg_config`.
9. **Distribution:** prebuilt for PostgreSQL 18 on Linux `x86_64` and `aarch64`, as in phase 5.
