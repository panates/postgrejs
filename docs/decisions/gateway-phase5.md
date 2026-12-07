# Gateway phase 5: logging in with the token

Status: decided on 2026-12-05 and built by 2026-12-06; "Built so far" records where the build
departed from the design. This page fills in the paragraph of [gateway.md](gateway.md) that starts
"Opening another connection as the user". As in [gateway-phase3.md](gateway-phase3.md) and
[gateway-phase4.md](gateway-phase4.md), each section first describes the problem and then what was
chosen and why. The list at the end records the
decisions themselves.

## What phase 5 delivers, and what it does not

Since phase 3, a new connection that presents its session's token joins the session, but it
still logs in to PostgreSQL with SCRAM. The proxy does not know the password, so the tab keeps it
in memory and answers SCRAM again on every reconnect and on every new connection of a `Pool`.

Phase 5 lets a connection with a live token reach PostgreSQL without the password. The
connection then logs in as the session's role through PostgreSQL 18's `oauth` authentication. A
validator module checks a one-time ticket, which the proxy issues for that connection, with the
agent. The browser does not change. It gets an `AuthenticationOk` where it used to get a SCRAM
request, and postgrejs already handles that the way it handles a server that trusts the
connection.

What phase 5 does not cover:

- **Servers before PostgreSQL 18.** They have no `oauth` method. A connection keeps logging in
  with SCRAM, as now.
- **Classic mode.** The validator has to reach something that knows the proxy's sessions, and on
  the database host that is the agent. A managed service, the reason classic mode exists, does
  not let anyone load a validator anyway. See "Set aside" below.
- **The first login.** It is still SCRAM between the browser and PostgreSQL. The token only
  stands in for a login the session has already made.
- **The pgrx extension.** gateway.md puts the validator in the agent's extension, with the
  sessions in shared memory. That is phase 6. Phase 5 builds the validator as a small module of
  its own, which asks the agent process over a Unix socket. The next section explains why the
  order works out this way.

## Why the validator comes before the extension

A validator is loaded the moment a login needs it, not at server start.
`oauth_validator_libraries` is a `PGC_SIGHUP` setting: a reload picks it up and no restart is
needed. Shared memory is the opposite. A module gets a segment only if it is in
`shared_preload_libraries`, which takes a restart, and gateway.md counts that restart as a cost
of the extension.

So a validator that keeps sessions in shared memory needs the extension, but one that asks the
running agent does not. Asking the agent costs one round trip over a local socket per login,
where shared memory would cost none. In exchange, phase 5 needs no restart and no new process,
and it works with the agent binary that phase 4 already ships. Phase 6 can then move the lookup
into shared memory without changing anything the proxy or the browser sees.

## How PostgreSQL 18 checks a bearer token

Read from the PostgreSQL 18 documentation and from `src/backend/libpq/auth-oauth.c` and
`hba.c` on `REL_18_STABLE`:

- **`pg_hba.conf`** names the method `oauth` with two required options, `issuer` and `scope`.
  They only go into the error sent to a client whose token was refused; the server checks
  neither of them. `validator` picks a library when more than one is loaded.
  `delegate_ident_mapping=1` makes the validator's answer final for the requested role, with no
  `pg_ident.conf` mapping. `oauth` is allowed on `local` lines as well as on `host` lines.
- **`oauth_validator_libraries`** lists the modules. A module exports
  `_PG_oauth_validator_module_init`, which returns a struct holding `PG_OAUTH_VALIDATOR_MAGIC`
  (`0x20250220`) and three callbacks. Only `validate_cb(state, token, role, result)` is
  required. It sets `result->authorized` and, optionally, `result->authn_id`, which must be
  allocated with `palloc` and is what `log_connections` shows as the identity. Returning
  `false` means the validator itself failed.
- **The wire exchange** is SASL with the mechanism `OAUTHBEARER` (RFC 7628). The server's
  `AuthenticationSASL` lists it, and the client's `SASLInitialResponse` is
  `n,,\x01auth=Bearer <token>\x01\x01`. A refused token gets a `SASLContinue` carrying a JSON
  error. The client answers it with a single `\x01`, and the server then sends `28000`.
- **The token** is checked only for its characters, the RFC's `b64token` set (letters, digits,
  `-._~+/`, then `=` padding). Everything else is up to the validator.
- **The validator runs inside the backend, during authentication**, under
  `authentication_timeout`. The documentation asks it to wait with `WaitLatchOrSocket` rather
  than block, so that the backend can still be signalled, and to log at `COMMERROR` rather than
  raise an error.

## Two routes to the server

`pg_hba.conf` chooses a method from the connection's type, address, database and role. It does
not look at what the client is able to send. The first login of a session has to use SCRAM and
a token login has to use `oauth`, yet both come from the same agent, for the same role and
database. They can only be told apart by the route they take.

Proposed: the agent gets a second backend for token logins, `[backend] token_socket` or
`token_address`, and the operator writes an `oauth` line for that route. For example, token
logins over the Unix socket and everything else over TCP:

```
# TYPE  DATABASE  USER  ADDRESS        METHOD
local   all       all                  oauth issuer="https://gateway.example.com" scope="postgrejs" validator=postgrejs_gateway delegate_ident_mapping=1
host    all       all   127.0.0.1/32   scram-sha-256
```

The opposite split works just as well, as does a second listen address. The agent does not care
which one is used. An agent without a token route works as it does today, and its proxies never
try a token login through it.

When the agent starts, it checks the route in the same way it already checks for passwordless
logins. It connects through the token route as the monitor URL's role and expects an
`AuthenticationSASL` that lists `OAUTHBEARER`. Otherwise it warns, and it leaves token logins out
of its `hello`.

## The ticket

The proxy could hand PostgreSQL the browser's own JWT, but the agent would then need every
proxy's public key and the session store to check it, and the JWT stays valid for minutes.

Proposed: a ticket of its own for each connection. It is 32 random bytes in base64url, issued by
the proxy after it has checked the token as it does now (signature, expiry, `sid`, role and
database). The ticket is bound to the role, the database and the `sid`, and it lives 30 seconds
and is used once. Nobody else ever sees it: it goes from the proxy to the agent inside the
tunnel, from the proxy to PostgreSQL inside the same stream, and from PostgreSQL to the agent
over the local socket.

**How the ticket reaches the agent.** It goes as an extra parameter of the `StartupMessage`,
`postgrejs.ticket`, on the stream that the proxy opens for the login. Today the agent copies a
stream's bytes without reading them. With token logins it reads the first message whole before
it connects, takes the parameter out, keeps the ticket, picks the token route, and sends
PostgreSQL the message without it. Sending the ticket on the stream itself,
rather than as a control message on stream 0, means it can never arrive after the login it
belongs to. It also means the tunnel needs no new message type. The proxy adds the parameter
only for an agent whose `hello` said `token_logins: true`, so an older agent never receives it.

## The exchange, step by step

1. The browser connects with a token. The proxy checks it, picks an agent for the database, and
   that agent offers token logins.
2. The proxy issues a ticket and opens a stream with the browser's `StartupMessage` plus
   `postgrejs.ticket`.
3. The agent takes the ticket out, records it, connects through the token route, and sends the
   rest of the message.
4. PostgreSQL answers with `AuthenticationSASL` listing `OAUTHBEARER`. The proxy is already
   holding the server's first answer back (phase 4, step 5). It answers with the
   `SASLInitialResponse` itself and does not pass the request on to the browser.
5. The PostgreSQL backend loads the validator, which sends the agent the ticket, the role and
   the database (`MyProcPort->database_name`). The agent removes the ticket from its table and
   answers yes when all three match and the ticket has not expired.
6. The validator sets `authorized` and `authn_id = "postgrejs-gateway:<sid>"`, so the server's
   log names the session.
7. PostgreSQL sends `AuthenticationOk`, the `ParameterStatus` messages and `ReadyForQuery`. The
   proxy passes them on from `AuthenticationOk` onwards, with the token inserted as it is now.

The passwordless-login refusal does not apply here. The server did ask for authentication, the
proxy answered it, and the answer was checked.

**When it fails.** PostgreSQL may ask for SCRAM on the token route, which means the route is
misconfigured. Or it may refuse the ticket, because the validator is missing, the agent restarted
in the meantime, or the ticket expired. In each case the proxy has not yet sent the browser a
byte of this server connection. Proposed: it closes that stream, logs a warning with the reason,
and opens a new stream through the agent's normal route with the original `StartupMessage`. The
browser then gets a SCRAM request and logs in as it did before phase 5. A broken token route
costs one extra connection per login and a line in the log, and no client fails because of it.

## The validator module

A shared library for PostgreSQL 18, `postgrejs_gateway`, of about two hundred lines. It reads one
setting, `postgrejs_gateway.agent_socket`, the agent's socket path. On each login it connects,
sends one line of JSON (`ticket`, `role`, `database`), waits for the answer with
`WaitLatchOrSocket`, and fills in the result. The connection is not kept: one login is one
question. If the agent cannot be reached or does not answer within two seconds, it returns
`authorized = false` and logs why, and the proxy falls back to SCRAM as described above.

**The language.** Proposed: C, built with PGXS (`make USE_PGXS=1`), in `gateway/validator/`.
The module is small. It needs `palloc`, `MyProcPort` and the latch functions, and C reaches them
with no bindings. CI already installs `postgresql-18` from the PGDG apt repository, and
`postgresql-server-dev-18` adds the headers. The alternative is pgrx, which phase 6 will use
anyway. It brings `cargo-pgrx`, an initialised PostgreSQL per version and a longer CI job, for a
module this size. Phase 6 can later rewrite it in Rust inside the extension, against shared
memory.

**Distribution.** A loadable module has to match the server's major version, platform and
architecture. Proposed for phase 5: the source in the repository, built by the operator
(`make && make install` with the right `pg_config`), plus prebuilt `.so` files for PostgreSQL 18
on Linux x64 and arm64, built in the release workflow. Packages for apt, yum or PGXN come later.

**The agent's side.** The agent listens on `[validator] socket`, a Unix socket that it creates
with mode `0660`. The group should be the one the `postgres` OS user is in, configured as
`[validator] group`. On Linux it also checks the peer's uid with `SO_PEERCRED`, against the
owner of the socket directory or a configured `uid`. Even a process that got past those checks
can do little: guessing a ticket is hopeless, and a ticket it does not hold is worth nothing.

## Set aside

- **Classic mode.** The validator would have to check the JWT itself, with every proxy's public
  key, and reach the state database for the `sid`. That means a connection from inside every
  backend to the proxies' database, on servers that are mostly managed and would not load the
  module anyway.
- **Choosing the method from the startup.** No `pg_hba.conf` field can see anything the client
  sends apart from the role and the database, and both of those are real names. Two routes is
  the only way.
- **Skipping the validator, with `trust` on the token route and the proxy as the guard.** This is
  exactly the passwordless login that phase 4 refuses. Anyone who could reach that route locally
  would be any role.
- **A ticket on the control stream.** It would race the stream it belongs to and need an
  acknowledgement or a wait on the agent. The `StartupMessage` parameter has neither problem.

## The driver

No change is needed. A token login reaches postgrejs as an `AuthenticationOk` with no request
before it, which it already accepts. `password` may already be a function, and postgrejs calls
it only when the server asks for a password. An application that would rather not keep the
password in memory can therefore ask the user from that function: with token logins working, it
is called only for the first login and after a session has ended. `docs/BROWSER.md` should say
so.

## Order of work

Each step is one commit after the user approves it, as in phases 3 and 4.

1. The agent's token route and validator socket: `[backend] token_socket` / `token_address`, the
   ticket table, `[validator]`, taking `postgrejs.ticket` out of the startup, the start-up check,
   and `token_logins` in the `hello`. Tested with a fake validator client and a fake server.
2. The proxy: tickets, answering `OAUTHBEARER`, the fallback to SCRAM. Tested against a fake
   agent and a fake server in the Rust tests.
3. The validator module in C, and a CI step that builds it against PostgreSQL 18 and installs
   it. The local docker setup gets the same. Tests against the real server: a token login, an
   expired ticket, a reused ticket, a stopped agent.
4. `pnpm run test:gateway:token`, the driver's whole suite through proxy and agent with token
   logins on, so every reconnect and every pool connection after the first goes through the
   validator.
5. The release: the prebuilt modules, `docs/BROWSER.md`, and gateway.md.

## Built so far

Step 1 is the agent's side: `[backend] token_socket` or `token_address`, the `[validator]`
section, the ticket table and the validator's socket in `crates/agent/src/token.rs`, and
`token_logins` in the `hello`. What it settled:

- **The session goes beside the ticket.** The validator's `authn_id` names the session, and the
  agent learns it from a second parameter, `postgrejs.session`, which it takes out with the
  ticket. A ticket without one closes the stream.
- **The proxy refuses the parameters from a client.** Since the agent trusts a ticket it finds
  in the `StartupMessage`, a browser that put one there itself would pick its own ticket. The
  proxy now closes such a connection with 1002 before anything reaches a server. This went in
  with step 1, so that no commit has an agent that could be fooled.
- **The question and its answer** are fields ended by a zero byte rather than JSON: the ticket,
  the role and the database, then `ok` and the `authn_id` or `no` and the reason. No name
  PostgreSQL accepts can hold a zero byte, so the C module needs no JSON reader and no escaping.
- **The socket's users.** The settings take a group id and a user id as numbers, not names:
  the agent then needs no lookup in the system's user database. Without a group the socket has
  mode `0600`; with one, `0660` and that group. It answers the agent's own user and the
  `[validator] uid`, read from the connection with `SO_PEERCRED`, and closes on anyone else. A
  socket a stopped agent left behind is replaced; anything else in its place stops the agent at
  startup.
- **The route check.** Before each dial, until a check gets an answer, the agent logs in on the
  token route as the monitor URL's role and looks for `OAUTHBEARER` in the server's
  `AuthenticationSASL`. The first answer holds for as long as the agent runs, and only a `true`
  sets `token_logins` in the `hello`. A route that cannot be reached is tried again at the next
  dial.
- **The first message is read only on a token route.** An agent without one copies a stream's
  bytes as before.

Step 2 is the proxy's side, in `crates/core/src/oauth.rs`. A login whose token checks out,
routed to an agent whose `hello` offered token logins, first tries the token route. What it
settled:

- **Only a token login gets a ticket.** A first login, a cancel request, and every login to an
  `[[upstream]]` or to an agent without token logins go as before.
- **The proxy's exchange with the server.** It holds the server's answer back until it is
  whole, as the passwordless check does. When the first authentication message is an
  `AuthenticationSASL` that lists `OAUTHBEARER`, the proxy answers it with the ticket. The client
  gets the server's bytes from `AuthenticationOk` on, so it never sees the request. The
  passwordless check does not run on such a login: the server did ask for a credential.
- **A refused ticket is finished properly.** On the `SASLContinue` that carries the error, the
  proxy sends the lone `\x01` the RFC asks for, so the server logs a failed authentication
  rather than a lost connection, and reads its `ErrorResponse` for the log.
- **The fallback** opens a new stream through the same agent, without a ticket, and writes the
  client's bytes to it as they came. The log names the reason at `warn`
  (`token_login_failed`). The whole exchange has ten seconds; a server that takes longer counts
  as a failure too.
- **Testing the chain.** One agent test runs it end to end: a client logs in with its password,
  a second connection presents the token, and a fake PostgreSQL asks the agent's validator
  socket about the ticket, as the C module will. The module and a real server come in step 3.

Step 3 is the validator module, `gateway/validator/postgrejs_gateway.c`, built with PGXS. What it
settled:

- **One setting.** `postgrejs_gateway.agent_socket` is `PGC_SIGHUP`, like
  `oauth_validator_libraries`, and has no default: a module whose setting is empty refuses every
  ticket and says why in the log. A client cannot set it, since the startup's options are
  applied only after authentication.
- **A second setting, added on 2026-12-07 after the gateway review.** The module believed any
  process at the socket path, so a local user who bound it while the agent was stopped could
  answer `ok` and, with `delegate_ident_mapping`, log in as any role. It now checks the peer's
  user with `getpeereid()` against `postgrejs_gateway.agent_uid` (`PGC_SIGHUP`, `-1` by default,
  meaning the server's own user), as the agent checks the module's.
- **Refused and failed are told apart.** When the agent says `no`, the module returns `true` with
  `authorized` false, and logs the agent's reason beside the role and the database. When it cannot
  ask (no socket, nobody listening, no answer within two seconds, an answer it cannot read), it
  returns `false`, and the server adds its own "internal error in OAuth validator module". Both
  end in `28000`, which the proxy takes as its cue to fall back. The module logs at
  `LOG_SERVER_ONLY`, so nothing it says reaches the client.
- **Waiting.** The socket is non-blocking, and every wait goes through `WaitLatchOrSocket` with
  `WL_EXIT_ON_PM_DEATH`, so the backend still answers its interrupts while the agent thinks.
- **The routes in a test.** `pg_hba.conf` matches the address a connection comes *from*. A second
  loopback address such as `127.0.0.2` is therefore no route of its own: Linux connects to it from
  `127.0.0.1`. The tests use `::1` for the token route and `127.0.0.1` for the usual one. In CI
  the `oauth` line goes in only for the module's own step, the job's last, because the driver's
  suite connects to `localhost` too, and Node tries `::1` first.
- **Tests on a Mac.** Docker Desktop cannot pass a Unix socket between the host and a container,
  so a server in the local `postgres` container cannot reach an agent on the host.
  `gateway/validator/docker-test.sh` runs the Rust tests inside one throwaway Linux container,
  beside a PostgreSQL 18 with the module loaded.
- **The tests**, in `crates/agent/tests/validator.rs`: a ticket that gets in once and shows as
  `oauth:postgrejs-gateway:<sid>` in `system_user`; a used ticket, one for another database and
  one never issued, all refused; an agent that does not answer, one that has stopped and one
  whose socket is gone; and the whole chain from a WebSocket client through the proxy and the
  agent to PostgreSQL. An expired ticket reaches the module as the same `no` a used one does, so
  the agent's unit tests cover it.

Step 4 is `pnpm run test:gateway:token`, the suite through the proxy and an agent that takes
token logins. What it settled:

- **The same variables as the Rust tests.** `support/test-gateway.mjs --token` reads
  `PGGATEWAY_TEST_TOKEN_ROUTE` and the `PGGATEWAY_TEST_VALIDATOR_*` variables, and hands them
  to the agent the suite starts as its own `PGAGENT_*` settings. CI sets them once for both.
- **Proof that the token was used.** A token login that fails falls back to the password
  without the client noticing, so a passing suite alone would not show that any login used its
  token. In this mode the proxy logs at `debug`, where it names a login that went through the
  token route. The WebSocket tests that join a session (a pool's second connection, a second
  connection with the first one's token, a reconnect) check that each did, and that no login
  fell back. In the other modes they check that none used the token.
- **`localhost` in the suite.** Node tries `::1` first, which is the token route here, so a
  connection the suite makes to `localhost` would meet the `oauth` line. The mode starts the
  suite with `--dns-result-order=ipv4first`.
- **Where it runs.** In CI, after the module's tests, which leave the module loaded. On a Mac
  it needs the same kind of Linux container as `docker-test.sh`, with Node beside Rust; the
  run that measured this step used one, but the repository does not carry it yet.

Step 5 is the release and the user's guide. What it settled:

- **Prebuilt modules.** The release workflow builds the module on Ubuntu 22.04 for `x86_64` and
  `aarch64` and attaches each as `postgrejs_gateway-<version>-pg18-<arch>-linux-gnu.tar.gz`. Built
  there, the module needs `GLIBC_2.17` and nothing but libc, so it loads on any Linux with a
  PostgreSQL 18 built with the default ABI settings. Each archive gets a `.sha256` of its own:
  the binaries' `SHA256SUMS` is rewritten by their own job, and a second writer would race it.
- **No LLVM bitcode** in the archives (`with_llvm=no`). The module is too small for JIT inlining
  to matter, and building without it needs no clang on the runner.
- **The guide.** `docs/BROWSER.md` has a section on token logins: the two routes in
  `pg_hba.conf`, installing and loading the module, the agent's flags, what the logs say, and
  `password` as a function, which postgrejs calls only when the server asks: with token logins,
  for a session's first login and after the session has ended.

## Decided

The user accepted every proposal on this page on 2026-12-05:

1. **Phase order:** the validator first, as a module of its own that asks the agent. The pgrx
   extension, with the sessions in shared memory, stays phase 6.
2. **Two routes:** the agent gets a second backend for token logins, and the operator splits
   `pg_hba.conf` by socket or address.
3. **The ticket:** a one-time ticket per connection, carried as a `StartupMessage` parameter,
   not the browser's JWT.
4. **On failure:** the proxy falls back to SCRAM without the browser noticing, and logs why.
5. **The validator's language:** C with PGXS.
6. **Distribution:** the source, plus prebuilt modules for PostgreSQL 18 on Linux x64 and arm64.
