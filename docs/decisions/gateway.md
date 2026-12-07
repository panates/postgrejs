# Gateway: reaching PostgreSQL from a browser

A browser cannot open a TCP socket, so it cannot speak to PostgreSQL. This repository will ship the
pieces that let it: postgrejs running in the browser over a WebSocket, a proxy that relays that
WebSocket to PostgreSQL, and an optional agent that lets the database reach the proxy without
opening a port of its own. The first of these, postgrejs in the browser, is done and on `dev` for
3.17.0. The proxy has started on `dev`: a plain `ws://` relay in classic mode, under `gateway/`.
The agent is not built yet. This page records what was decided on 2026-11-28
and 2026-11-29, why, and what was set aside.

`docs/BROWSER.md` is the user's guide to the browser build and to the relay it connects through, and
`docs/GATEWAY.md`, with the `docs/GATEWAY-*.md` files beside it, the guide to the proxy and the agent.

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
database. Phase 6 packaged the same crate as a pgrx extension for those who want no separate
process. The extension is a packaging choice, not a second implementation.

Configuration is the proxy's address and a registration key; as an extension, a few settings in
`postgresql.conf`. The agent registers the database's name, version and whether it is a primary or
a replica, so the proxy needs no configuration per database and routes writes to the new primary
after a failover.

Two costs remain: the database host needs outbound access to the proxy, which some locked-down
networks block, and the extension form still needs a restart.

## Several proxies from the start

Several proxy instances behind one name is the first release, not a later one, because adding it
afterwards would change the token format, the tunnel protocol and the session store - all three
break clients and installed agents.

- **The tunnel.** An agent connected to one proxy is unreachable from the others, so it keeps a
  tunnel to each. Resolving the gateway's name to every address works only where DNS lists every
  proxy, so phase 4 has the proxies list each other in the state database and tell their agents.
  Every proxy reaches every database directly, and the proxies need no mesh between them.
- **Tokens** verify on any proxy (below).
- **Sessions** live in a shared store with a cache in each proxy (below).
- **Version fields** in the tunnel handshake and in the token, so later changes are negotiated
  rather than breaking.

## Authentication

PostgreSQL is the identity source; there is no second password. Its roles, `VALID UNTIL` and
`NOLOGIN` already say who may connect. Phase 7 ([gateway-phase7.md](gateway-phase7.md)), decided on
2026-12-07, adds an exception for the first login: an access token, from the application's identity provider or
made by the proxy, that names the role, so that no database password reaches the browser.

**Login** is SCRAM between the browser and PostgreSQL, through the tunnel. SCRAM never sends the
password, so the proxy does not see it either. TLS ends at the proxy, so channel binding
(`SCRAM-SHA-256-PLUS`) cannot be offered; plain `SCRAM-SHA-256` is what works. The proxy reads the
startup phase to learn the outcome. The connection that logged in stays open and needs no token.

**The token** is for reconnecting: a dropped network, a reloaded page, a second connection. It is a
JWT with `sid`, `sub` (the role), `aud` (the target database), `kid` and `ver`, valid for 5 to 15
minutes and signed with Ed25519. Each proxy generates its own key pair and publishes the public key
to the shared store; any proxy verifies any token by its `kid`. No secret is distributed, and key
rotation falls out of the same mechanism.

**Checking it is two steps.** The signature and expiry first, which rejects a forged or stale token
without looking anything up. Then the `sid`, which is what makes revocation immediate; the token's
lifetime stops being what security rests on. Both run on each new connection and reconnect, not on
each query, since a WebSocket lives long.

**The session store** is a table in a small PostgreSQL database that belongs to the proxy cluster,
not in the customer's database: classic mode then needs no schema in the customer's database, and
each proxy holds a single `LISTEN` connection. Each proxy caches sessions in memory, and a
revocation is a `DELETE` followed by a `NOTIFY` that every proxy hears.

**Revocation reaches open connections.** A token that expires does not close a WebSocket, and
PostgreSQL itself does not end existing sessions on `ALTER ROLE ... NOLOGIN`. The proxy keeps
`sid -> open connections` and on revocation closes the WebSocket and the backend. Revocations made
outside the proxy - `NOLOGIN`, a changed password, `DROP ROLE` - are found by checking the role
about once a minute, because event triggers do not fire for commands on roles.

**Opening another connection as the user.** After login the proxy does not know the password.
Connecting as a gateway role and running `SET ROLE` was rejected: with raw SQL passing through,
the user can `RESET ROLE` back to the gateway role. PostgreSQL 18's `oauth` authentication solves it
properly - `pg_hba.conf` names the method, `oauth_validator_libraries` loads a validator module,
PostgreSQL validates the token at connect time, and the backend runs as the real user. For each
login the proxy issues a one-time ticket and hands it to the agent, which keeps it until the
validator asks. Phase 5 built the validator as a small module of its own that asks the running
agent over a Unix socket. It needs no restart and no extension. Phase 6 moved the tickets into
shared memory: the extension keeps them there, and its own validator reads them in the backend.

Before PostgreSQL 18 there is no equally clean path. Token mode is offered on 18 and later; on older
servers every new connection runs SCRAM again, with the password held in the tab's memory.

**Only SCRAM through an agent.** Decided by the user on 2026-12-07, before the first release:
through an agent the proxy relays a login only when the server asks for SCRAM, or for
`OAUTHBEARER` on the token route. A server that asks for a cleartext or MD5 password, GSSAPI or
SSPI gets the browser a `28000` from the proxy instead, and the log says `method_refused`. A
review found that the driver answers a cleartext or MD5 request, so anyone holding a registration
key, or a compromised agent host, could collect passwords from browsers, against phase 4's promise
that SCRAM keeps the password from the agent ([gateway-phase4.md](gateway-phase4.md)). A role
behind an agent with an `md5` line in `pg_hba.conf` can no longer log in through it;
GATEWAY-AGENT.md tells its owner to switch the role to SCRAM. `[[upstream]]` servers, which the
proxy reaches itself, are not limited this way.

**Origin.** A WebSocket handshake is not subject to CORS. The proxy checks the `Origin` header
against a configured list, or a page on another site could open a connection with the user's
cookies.

## The client contract

Reconnecting is a new PostgreSQL session: temporary tables, prepared statements and `SET` values
are gone. The browser client reports a reconnect as an event and never resumes silently in the
middle of a transaction. This is part of the first release's API, because applications will be
written against whichever behaviour ships first.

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

1. postgrejs in the browser: the browser build, the WebSocket socket, and SCRAM on WebCrypto with
   MD5 in JavaScript. Done, on `dev` for 3.17.0.
2. The proxy in classic mode: `wss`, `Origin` checking, SCRAM passing through, the relay.
3. Sessions and tokens: the shared store, per-proxy keys, revocation over `NOTIFY`, closing live
   connections. Designed in [gateway-phase3.md](gateway-phase3.md).
4. The agent binary and the tunnel protocol, with a tunnel to every proxy. Designed in
   [gateway-phase4.md](gateway-phase4.md). Done, on `dev`.
5. The PostgreSQL 18 `oauth` validator. Designed in [gateway-phase5.md](gateway-phase5.md). Done,
   on `dev`.
6. The agent as a pgrx extension. Designed in [gateway-phase6.md](gateway-phase6.md). Done, on
   `dev`.
7. Logging in with an access token instead of a password, from the application's identity
   provider or made by the proxy. Designed in [gateway-phase7.md](gateway-phase7.md). Done, on
   `dev`, to be released in the gateway's 1.0.0.

Phase 2 has started. Its first slice is on `dev`: `postgrejs-gateway` relays plain `ws://`
connections to one PostgreSQL server given on the command line, sends binary frames only, closes on
a text frame with code 1003, and writes everything the client sent before its close to PostgreSQL
before shutting the TCP side, which is what a cancel request needs. `pnpm run test:gateway` runs
the whole test suite with the WebSocket tests going through it.

The second slice adds `wss://` and the `Origin` check. TLS uses rustls on the `ring` provider, so the
release builds need no cmake or NASM. The certificate and key are PEM files given on the command
line. They were read once at first; since then a `SIGHUP`, and on 2026-12-06 a check of the files
every minute, serve a renewed certificate without a restart (see
[gateway-config.md](gateway-config.md#certificates)). The
`Origin` check is an allowlist, and an empty one admits no browser. A request with no `Origin` header
is let through, because only a non-browser client omits it, and such a client can forge the header
anyway. CI runs the suite through the proxy over both `ws://` and `wss://`.

Phase 3's first step reads the startup. The proxy waits for the client's first message before it
connects to PostgreSQL, so a client that sends nothing, or a first message PostgreSQL would refuse
(close code 1002), never reaches the database. It answers an `SSLRequest` or `GSSENCRequest` with
`N` itself. After a `StartupMessage` it finds where each of the server's messages ends, for the
whole session, and logs the login with its role and database. A cancel request passes through
unread. The login counts as successful at the first `ReadyForQuery`, not at `AuthenticationOk`:
PostgreSQL sends `AuthenticationOk` before it checks that the database exists and that the role
may log in, and the Rust tests against a real server showed a missing database failing after it.

The second step adds sessions, in the proxy's memory. A login opens one, and the token reaches the
client as the `ParameterStatus` the phase 3 design describes, before the first `ReadyForQuery`; a
renewal waits for the end of whatever message the server is in the middle of. A connection that
presents a token in its subprotocol list joins that session. Two cases the design left open were
settled in the code. A token that fails any check (signature, expiry, a session that has ended)
closes the connection with 4003 before PostgreSQL sees it, the same code as a revoked session,
because either way the session the client thought it had is gone. A token for another role or
database closes it with 1008, a policy violation, since that is a client mistake or an attack
rather than the end of a session. The tokens are signed with `ring`, already in the tree under
rustls, and the log lines now say "connection" for a WebSocket and keep "session" for a login
session.

The third step puts the sessions in the state database given by `--state-url`, through
`tokio-postgres`. A proxy creates the schema from the phase 3 design under an advisory lock, with a
version row, and refuses a database whose schema is newer than it knows. It publishes its public
key at startup and looks other proxies' keys up by `kid` when a token names one. In memory it keeps
only the sessions it has connections in, and asks the database about any other. `LISTEN
gateway_revoke` ends a deleted session's connections on every proxy, and after the listening
connection breaks, the proxy checks its sessions against the database, since it may have missed a
revocation. Two things the design did not spell out were settled here. The idle timeout counts
across proxies: every proxy marks the sessions it has connections in as used a few times per idle
period, and every proxy deletes the sessions unused for longer, which closes them everywhere
through the same trigger. A key's `retire_at` is refreshed on the same round, to the token lifetime
plus two rounds ahead, so a key whose proxy stopped retires once its last token has expired. The
connection to the state database had no TLS at first. It came on 2026-12-06, for the monitor URLs
of the proxy and the agent as well: the URL's `sslmode` decides, as in libpq, and the user chose
that `require` also checks the certificate and its name, which libpq leaves to `verify-full`, while
`prefer` checks it only against a CA file given for it, so that Debian's and Ubuntu's self-signed
default keeps working. tokio-postgres reads no `sslmode` beyond `require`, nor `sslrootcert`,
which is why the CA file is a setting of its own (`state.ca_file`, `monitor.ca_file`, and the
agent's `backend.monitor_ca_file`). The connector is `crates/core/src/pg_tls.rs`. It offered no
channel binding at first, so a URL that said `channel_binding=require` could not connect; the same
day it came, at the user's request: `tls-server-end-point`, the certificate hashed with its own
signature's hash, read from the certificate by a few lines of DER rather than a parser crate.
SHA-256 stands in for MD5 and SHA-1 as RFC 5929 says. Ed25519 names no hash, nor does PostgreSQL
bind to it; RSA-PSS keeps its hash in parameters the reader does not take, and ring has no
SHA-224, so those three go without binding, and `channel_binding=require` refuses them. Under
`channel_binding=prefer` binding stops a man in the middle only if he lets TLS through with a
certificate that can be bound; `require` stops him outright, even where the certificate goes
unchecked.

The fourth step polls roles. With `--monitor-url`, a proxy reads `pg_roles` every
`--monitor-interval` (a minute by default) for the roles of the sessions it has connections in, and
ends the sessions of any role that is gone, `NOLOGIN` or past `VALID UNTIL`, on every proxy through
the state database. A session with no connections is not checked: it can only be used again
through a new login, and PostgreSQL refuses that for such a role. A bad `--monitor-url` stops the
proxy at startup; a server that cannot be reached later is retried on the next round.

The fifth step is the driver. `PgSocket` takes the token out of the `ParameterStatus` stream into a
store, so it never lands in `sessionParameters`, which applications log, and presents it as a
subprotocol on the next WebSocket it opens; a cancel request goes without it. A `Connection` keeps
its token in memory, a `Pool` one for all its connections, and `gatewayTokenStore` replaces either.
The subprotocols are sent only when there is a token, because Chrome fails a handshake that asked
for subprotocols when the server picks none, and a relay without sessions never picks one. Three
things were settled in the code. A token refused at login (4003 or 1008) is forgotten and the
connection logs in again without it at once, since that is what a page reloaded after the idle
timeout needs, and what the connection would have done with no token. A 4003 on a connection that
was up is reported as `ConnectionLostError` with `sessionEnded` set, and nothing reconnects after
it. Reconnecting is opt-in through a `reconnect` hook that returns a delay or `false`, as the user
decided on 2026-12-05: the default stays what it was, a connection that drops stays closed, and
neither `pg` nor `postgres.js` reconnects a single connection by itself either. A reconnect sends
the `listen()` subscriptions again and then emits `reconnect`; the pool's `listen()` connection
now uses the same mechanism, with a 500 ms delay when there is no hook, as before. Logging out is
`close({ logout: true })`, which closes with 4001.

Every option of the proxy can also be given as a `PGGATEWAY_*` environment variable,
through clap's `env` feature, with the flag winning. It was added after phase 3 because the state
and monitor URLs can carry a password, and a command line is readable by every user of the
machine; containers also pass settings this way more often than as arguments.

A configuration file followed the same day, once the user asked for several upstreams, a reload on
`SIGHUP` and a JSON log: none of the three fits in flat flags. Its design and what was decided in
the code are in [gateway-config.md](gateway-config.md).

Phase 4 added `postgrejs-agent` and the proxy's agents' listener. The agent dials out to every
proxy over a WebSocket with yamux inside, registers its databases with a key the proxy holds only
the hash of, and opens a connection to its server for each login the proxy routes through it.
Along the way the proxy began refusing any login a server lets in without a password, in every
mode, unless `allow_passwordless` is set. What each step settled is in
[gateway-phase4.md](gateway-phase4.md); how to run the agent is in
[GATEWAY-AGENT.md](../GATEWAY-AGENT.md#agents-a-server-the-proxy-cannot-reach).

## Still open

The state database, the token's lifetime and where the browser keeps the token were settled for
phase 3 on 2026-12-04: see [gateway-phase3.md](gateway-phase3.md). How agents find every proxy
where DNS does not list them all was settled for phase 4 on 2026-12-05: see
[gateway-phase4.md](gateway-phase4.md). Who issues the certificates and how they rotate, and the
limits at the proxy, were settled on 2026-12-06: see
[gateway-config.md](gateway-config.md#certificates). So were the metrics and health checks of the
proxy and the agent: see [gateway-config.md](gateway-config.md#metrics).

The product's name was settled the same day: it stays postgrejs gateway, with its parts
`postgrejs-gateway`, `postgrejs-agent` and the extension `postgrejs_agent`. Only postgrejs speaks
its subprotocol, so a name of its own would promise a product that stands apart from the driver,
which it does not. A protocol opened to other clients would be the time to look again.

Nothing else is open at the moment.
