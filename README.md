<!--suppress HtmlDeprecatedAttribute -->
<p align="center">
  <a href="https://www.postgrejs.com/" target="_blank" rel="noopener noreferrer">
    <img src="https://www.postgrejs.com/img/postgrejs-header-block.webp" width="1280" alt="PostgreJS Logo" />
  </a>
</p>

A PostgreSQL client for Node.js and Bun, written in TypeScript.

[![NPM Version][npm-image]][npm-url]
[![NPM Downloads][downloads-image]][downloads-url]
[![CI Tests][ci-test-image]][ci-test-url]
[![Test Coverage][coveralls-image]][coveralls-url]

[Documentation](https://www.postgrejs.com/) ·
[Getting Started](https://www.postgrejs.com/docs/getting-started/installation) ·
[Benchmarks](https://www.postgrejs.com/docs/getting-started/benchmarks) ·
[Issues](https://github.com/panates/postgrejs/issues)

## Why PostgreJS?

**PostgreJS** is a PostgreSQL driver for Node.js and Bun built from the wire protocol up - no `libpq`, no native bindings,
just TypeScript talking directly to PostgreSQL. That from-scratch design is also what makes it fast and light: every
byte on the wire is handled by code written for exactly that purpose, with a binary-first protocol, shared buffers,
and row/column decoding pipelines built to avoid unnecessary allocation, instead of generic string plumbing bolted
onto a client meant for text.

### Blazing Fast

The numbers back it up. In PostgreJS's own benchmark suite - run head-to-head against
[`pg`](https://github.com/brianc/node-postgres) (node-postgres) and [`postgres`](https://github.com/porsager/postgres)
(postgres.js) on identical workloads - PostgreJS opens a connection up to **3x faster** than postgres.js, pushes
pooled queries through up to **6.5x faster** than pg, and fetches large result sets nearly **5x faster** than pg
too. It's also the only one of the three Node drivers with a complete binary wire protocol across every data
type, rather than falling back to text for most of them. See [`docs/BENCHMARKS.md`](docs/BENCHMARKS.md) for the full
methodology and every scenario.

The same suite runs under Bun, where Bun's own built-in `Bun.sql` joins the comparison as a fourth client - see
[`docs/BENCHMARKS-bun.md`](docs/BENCHMARKS-bun.md).

### Small Footprint

The same benchmarks show it using a fraction of the memory: peak heap usage typically runs **3-7x lower** than both
pg and postgres.js - as much as **7x lower** when streaming cursors or fetching large arrays - and it spends a
fraction of the time either of them does in garbage collection. Shared buffers and decode paths that read values
straight out of the wire buffer leave far less garbage behind per row, so there's less for the GC to clean up in
the first place.

### Batteries Included

Speed and memory aside, PostgreJS is also the most complete driver of the three: a dynamic `sql` tag for
composable, parameterized SQL, per-query type mapping, and TC39 Explicit Resource Management (`using`) support are
unique to it, alongside a feature set most drivers spread across several add-on packages - connection pooling,
prepared statements, server-side cursors, LISTEN/NOTIFY, bulk `COPY` streams, logical replication, large objects,
two-phase commit, multi-host failover, and SCRAM channel binding - all in the one package, written in
strictly-typed TypeScript from the ground up.

### Bring Your Own ORM

PostgreJS is a driver, not a framework, so what you build on top of it stays your choice:

<!-- The same cards as the integrations section on postgrejs.com: each
     project's full logo, which carries its name, over the one-line
     description, linking to its integration page. HTML because GitHub and npm
     strip CSS.

     Each logo is two links, one per theme. GitHub hides a link whose href ends
     in #gh-dark-mode-only or #gh-light-mode-only according to its own theme
     setting; a <picture> would follow the OS theme instead, and npm moves its
     <img> out of the link. npm has no such rule and a light page, so the build
     drops the dark links from the README it publishes (support/npm-readme.mjs).

     Each row has a <tbody> of its own, so GitHub's tr:nth-child(2n) striping,
     which counts within the parent, never greys the second row. -->
<table>
  <tbody><tr>
    <td align="center" width="280" valign="top"><br>
      <a href="https://www.postgrejs.com/docs/integrations/sqb#gh-light-mode-only"><img src="https://www.postgrejs.com/img/sqb-full-light.svg" alt="SQB" height="40"></a><a href="https://www.postgrejs.com/docs/integrations/sqb#gh-dark-mode-only"><img src="https://www.postgrejs.com/img/sqb-full-dark.svg" alt="SQB" height="40"></a><br><br>
      Panates' own multi-dialect ORM and query builder. Its PostgreSQL adapter is built directly on postgrejs.<br><br>
    </td>
    <td align="center" width="280" valign="top"><br>
      <a href="https://www.postgrejs.com/docs/integrations/joist#gh-light-mode-only"><img src="https://www.postgrejs.com/img/joist-full-light.svg" alt="Joist" height="40"></a><a href="https://www.postgrejs.com/docs/integrations/joist#gh-dark-mode-only"><img src="https://www.postgrejs.com/img/joist-full-dark.svg" alt="Joist" height="40"></a><br><br>
      Joist 2.5 ships a postgrejs driver of its own, which keeps each row undecoded until an entity reads it.<br><br>
    </td>
    <td align="center" width="280" valign="top"><br>
      <a href="https://www.postgrejs.com/docs/integrations/knex#gh-light-mode-only"><img src="https://www.postgrejs.com/img/knex-full-light.svg" alt="Knex.js" height="40"></a><a href="https://www.postgrejs.com/docs/integrations/knex#gh-dark-mode-only"><img src="https://www.postgrejs.com/img/knex-full-dark.svg" alt="Knex.js" height="40"></a><br><br>
      A SQL query builder, with Objection on top of it. Your queries, migrations and seeds stay as they are.<br><br>
    </td>
  </tr></tbody>
  <tbody><tr>
    <td align="center" width="280" valign="top"><br>
      <a href="https://www.postgrejs.com/docs/integrations/kysely#gh-light-mode-only"><img src="https://www.postgrejs.com/img/kysely-full-light.svg" alt="Kysely" height="40"></a><a href="https://www.postgrejs.com/docs/integrations/kysely#gh-dark-mode-only"><img src="https://www.postgrejs.com/img/kysely-full-dark.svg" alt="Kysely" height="40"></a><br><br>
      A type-safe SQL query builder. Run it on postgrejs instead of pg with a drop-in dialect.<br><br>
    </td>
    <td align="center" width="280" valign="top"><br>
      <a href="https://www.postgrejs.com/docs/integrations/drizzle#gh-light-mode-only"><img src="https://www.postgrejs.com/img/drizzle-logo-light.svg" alt="Drizzle ORM" height="34"></a><a href="https://www.postgrejs.com/docs/integrations/drizzle#gh-dark-mode-only"><img src="https://www.postgrejs.com/img/drizzle-logo-dark.svg" alt="Drizzle ORM" height="34"></a><br><br>
      A lightweight TypeScript ORM: schema, relational queries and migrations on postgrejs.<br><br>
    </td>
    <td align="center" width="280" valign="top"><br>
      <a href="https://www.postgrejs.com/docs/integrations/typeorm#gh-light-mode-only"><img src="https://www.postgrejs.com/img/typeorm-full-light.svg" alt="TypeORM" height="40"></a><a href="https://www.postgrejs.com/docs/integrations/typeorm#gh-dark-mode-only"><img src="https://www.postgrejs.com/img/typeorm-full-dark.png" alt="TypeORM" height="40"></a><br><br>
      A pg-compatible facade. Bring postgrejs to TypeORM by changing one line.<br><br>
    </td>
  </tr></tbody>
  <tbody><tr>
    <td align="center" width="280" valign="top"><br>
      <a href="https://www.postgrejs.com/docs/integrations/prisma#gh-light-mode-only"><img src="https://www.postgrejs.com/img/prisma-full-light.svg" alt="Prisma" height="40"></a><a href="https://www.postgrejs.com/docs/integrations/prisma#gh-dark-mode-only"><img src="https://www.postgrejs.com/img/prisma-full-dark.svg" alt="Prisma" height="40"></a><br><br>
      A driver adapter. Run a Prisma schema on postgrejs instead of pg.<br><br>
    </td>
    <td align="center" width="280" valign="top"><br>
      <a href="https://www.postgrejs.com/docs/integrations/mikro-orm#gh-light-mode-only"><img src="https://www.postgrejs.com/img/mikro-orm-full-light.svg" alt="MikroORM" height="40"></a><a href="https://www.postgrejs.com/docs/integrations/mikro-orm#gh-dark-mode-only"><img src="https://www.postgrejs.com/img/mikro-orm-full-dark.svg" alt="MikroORM" height="40"></a><br><br>
      A data-mapper ORM with a unit of work. Your entities, repositories and migrations stay as they are.<br><br>
    </td>
    <td width="280"></td>
  </tr></tbody>
</table>

Each adapter hands the compiled SQL straight to this client, with no `pg` left anywhere in the chain, and each is
compared query by query against the driver it replaces - and, where the project ships a suite of its own, run
against that too. So adopting one is a change to how the connection is created and nothing else.

Joist's is the Joist project's own, and uses `RowDecoder` to leave each cell undecoded until an entity reads it.
Codegen and migrations there still run on `pg`, though the runtime does not.

### OpenTelemetry Instrumentation

Every query, prepared statement, pipeline, cursor fetch, `COPY`, transaction command, connection attempt and pool
checkout is published on Node's `diagnostics_channel`, and nothing is published while nobody listens.
[`postgrejs-otel`](https://github.com/panates/postgrejs/tree/main/packages/otel) turns those events into OpenTelemetry
spans that follow the stable database semantic conventions, and records the database client metrics: operation
duration, returned rows, and the pool's connections, waiting callers, wait time and timeouts. It patches nothing, so
import order and bundling make no difference, and it runs on Node.js and Bun.

```ts
import { NodeSDK } from '@opentelemetry/sdk-node';
import { PostgrejsInstrumentation } from 'postgrejs-otel';

new NodeSDK({ instrumentations: [new PostgrejsInstrumentation()] }).start();
```

A cursor's `FETCH` spans link back to the query that opened the cursor, and an optional SQL comment carries the trace
context to the server, where it shows up in `pg_stat_activity` and the server logs.

### Runs Where You Run

<!-- Same card shape as the adapters above, for the same reason: GitHub strips CSS, and a table
     is the one layout that survives everywhere the README is read. -->
<table>
  <tr>
    <td align="center" width="230" valign="top">
      <a href="https://www.postgrejs.com/docs/getting-started/benchmarks"><img src="https://www.postgrejs.com/img/nodejs-logo.svg" alt="Node.js" height="46"></a><br><br>
      <b><a href="https://www.postgrejs.com/docs/getting-started/benchmarks">Node.js</a></b><br>
    </td>
    <td align="center" width="230" valign="top">
      <a href="https://www.postgrejs.com/docs/getting-started/benchmarks-bun"><img src="https://www.postgrejs.com/img/bun-logo.svg" alt="Bun" height="46"></a><br><br>
      <b><a href="https://www.postgrejs.com/docs/getting-started/benchmarks-bun">Bun</a></b><br>
    </td>
    <td align="center" width="230" valign="top">
      <a href="https://www.postgrejs.com/docs/guides/cloudflare-workers"><img src="https://www.postgrejs.com/img/cloudflare-logo.svg" alt="Cloudflare Workers" height="46"></a><br><br>
      <b><a href="https://www.postgrejs.com/docs/guides/cloudflare-workers">Cloudflare Workers</a></b><br>
    </td>
    <td align="center" width="230" valign="top">
      <a href="https://www.postgrejs.com/docs/guides/browsers"><img src="https://www.postgrejs.com/img/browser-chrome.svg" alt="Chrome" height="34"> <img src="https://www.postgrejs.com/img/browser-firefox.svg" alt="Firefox" height="34"> <img src="https://www.postgrejs.com/img/browser-safari.svg" alt="Safari" height="34"> <img src="https://www.postgrejs.com/img/browser-edge.svg" alt="Edge" height="34"></a><br><br>
      <b><a href="https://www.postgrejs.com/docs/guides/browsers">Web Browsers</a></b><br>
    </td>
  </tr>
</table>

Node and Bun run **the same test suite** in CI on every push - Node across 22, 24 and 26 against PostgreSQL 12, 16,
18 and 19, Bun against 18 - so neither is a target that merely ought to work. Workers is not in that matrix yet: it
was measured by hand against PostgreSQL 18, a plain connection and a TLS one, and what the runtime does and does not
allow is written down in [the Cloudflare Workers guide](https://www.postgrejs.com/docs/guides/cloudflare-workers).

Browsers connect too, through a WebSocket relay that copies bytes to PostgreSQL: give its `wss://` address as the
host and the bundler picks the package's browser build on its own. CI builds that bundle and logs in with it on
every push, and it was run by hand in Chrome against PostgreSQL 18. What the relay must do and what it exposes are
in [the browser guide](https://www.postgrejs.com/docs/guides/browsers).

The relay can be `postgrejs-gateway`, the proxy this repository builds in Rust. It checks the page's origin, keeps
a session for each login, limits connections, and through `postgrejs-agent` reaches a database that takes no
connections from outside. It is released on its own, from 1.0.0, with binaries and container images
under `gateway-v*` tags; see [the gateway guide](https://www.postgrejs.com/docs/guides/gateway).

## Installation

```bash
$ npm install postgrejs --save
```

## Documentation

### Please read the [documentation](https://www.postgrejs.com/) for detailed usage

Upgrading from 3.5? See [docs/MIGRATION-v3.5-to-v3.6.md](docs/MIGRATION-v3.5-to-v3.6.md) - `query()` no longer stops at
100 rows, and `fetchAsString` now returns the server's own text.

## Library Overview

- **Language:** Pure JavaScript, with no native/binary dependencies to compile or ship.
- **Strictly typed:** Written entirely in TypeScript, with types shipped alongside the package.
- **Modern module format:** Ships as ESM; Node 22.12+ can `require()` it from CommonJS code as well.
- **Promise-based API:** Every asynchronous operation returns a promise - no callbacks to wrangle.
- **Rigorously tested:** A test suite covering the wire protocol, every data type, and connection-handling edge case,
  run on every push against PostgreSQL 12 through 18.

## Feature Comparison

How PostgreJS compares to [`pg`](https://github.com/brianc/node-postgres) (node-postgres) and
[`postgres`](https://github.com/porsager/postgres) (postgres.js). Every row was checked against the libraries' own
source rather than their documentation — versions compared: **PostgreJS 3.4.0, pg 8.23.0, postgres.js 3.4.9**. ✅ built
in · 🟡 partial or needs a separate package · ❌ not supported.

| Feature                           |       PostgreJS        |          pg           |   postgres.js    |
|:---------------------------------|:----------------------:|:-------------------:|:----------------:|
| ***Packaging***                   |                        |                       |                  |
| Packages to install               |           1            |    4     |        1         |
| Module system                     |          ESM           |        ESM/CJS        |     ESM/CJS      |
| Language                          |           TS           |    JS    | JS  |
| Cloudflare Workers                |    ✅    |   🟡    | ✅ |
| ***Wire protocol***               |                        |                       |                  |
| Protocol version                  |          3.2           |          3.0          |       3.0        |
| Simple Query protocol             |           ✅           |          ✅           |        ✅        |
| Extended Query protocol           |           ✅           |          ✅           |        ✅        |
| Text wire format                  |           ✅           |          ✅           |        ✅        |
| Binary wire format                |           ✅           |    🟡    | ❌  |
| Per-column format selection       |           ✅           |          ❌           |        ❌        |
| Long cancel key (opt-in)          |           ✅           |          ❌           |        ❌        |
| Legacy Function Call protocol     |           ✅           |          ❌           |        ❌        |
| Graceful protocol renegotiation   |           ✅           |          ❌           |        ❌        |
| ***High-level API***              |                        |                       |                  |
| Object and array row modes        |           ✅           |          ✅           |        ✅        |
| Dynamic SQL helpers               |      ✅ `sql` tag      |          ❌           |        ✅        |
| Per-query type mapping            |           ✅           |    ❌    | ❌  |
| Query cancellation                |     ✅ AbortSignal     |          ✅           |        ✅        |
| Per-query timeout                 |     ✅ AbortSignal     |          ✅           | ❌  |
| Reference counters                | Connection / Statement |          ❌           |        ❌        |
| Caller kept in async error stacks |           ✅           |    🟡    | 🟡  |
| Error located in the SQL text     |    ✅ line and mark    |       🟡 offset       |    🟡 offset     |
| TC39 Explicit Resource Management |           ✅           |          ❌           |        ❌        |
| ***Querying***                    |                        |                       |                  |
| Query parameters                  |           ✅           |          ✅           |        ✅        |
| Parameter type casting            |           ✅           |   🟡    |        ✅        |
| Prepared statements |     ✅ automatic      |      ✅ manual       |   ✅ automatic   |
| Statement-level rollback |     ✅ automatic      |          ❌           |    🟡 manual     |
| Scoped transaction helper |     ✅ nests      |          ❌           |        ✅        |
| Batch execution     |           ✅           |          ❌           |        ❌        |
| Multi-statement round trip |     ✅     |          ❌           |        ❌        |
| Multi-statement scripts           |           ✅           |          ✅           |        ✅        |
| Server-side cursors               |           ✅           |   🟡    |        ✅        |
| `COPY TO` / `COPY FROM`           |           ✅           |   🟡    |        ✅        |
| Binary COPY encoding |           ✅           |          ❌           |        ❌        |
| Row count after a COPY            |           ✅           |          ✅           |        ❌        |
| ***Transaction management***      |                        |                       |                  |
| Transaction API                   |           ✅           |          ❌           |        ✅        |
| Savepoints                        |           ✅           |          ❌           |        ✅        |
| Two-phase commit API              |           ✅           |          ❌           | 🟡 |
| ***Session management***          |                        |                       |                  |
| Built-in connection pool          |           ✅           |          ✅           |   ✅ implicit    |
| Pipelining on one connection      |     ✅ opt-in/call     |   ✅ opt-in/client    |   ✅ automatic   |
| Graceful shutdown                 |           ✅           |   ❌    |        ✅        |
| Multiple hosts                    |           ✅           |          ❌           |        ✅        |
| LISTEN/NOTIFY                     |           ✅           |   🟡    |        ✅        |
| Web browser support               |           ✅           |          ❌           |        ❌        |
| ***Data types***                  |                        |                       |                  |
| Text encoders                     |          125           | generic |        14        |
| Text decoders                     |          125           |          44           | 12 |
| Binary encoders                   |   121    |          ❌           |        ❌        |
| Binary decoders                   |          125           |          16           |        ❌        |
| Multidimensional arrays           |       ✅ binary        | 🟡 text |     🟡 text      |
| ***Security***                    |                        |                       |                  |
| SSL/TLS                           |           ✅           |          ✅           |        ✅        |
| Direct TLS negotiation (PG17)     |           ✅           |          ✅           |        ✅        |
| Cleartext, MD5, SCRAM-SHA-256     |           ✅           |          ✅           |        ✅        |
| SCRAM channel binding (`-PLUS`)   |       ✅ default       |       ✅ opt-in       |        ❌        |
| ***Beyond querying***             |                        |                       |                  |
| Logical replication               |           ✅           |   🟡    |        ✅        |
| Large object API                  |           ✅           |          ❌           |        ✅        |
| Native libpq bindings             |           ❌           |   🟡    |        ❌        |
| ***Observability***               |                        |                       |                  |
| `diagnostics_channel` events      |    ✅    |          ❌           | ✅ |
| OpenTelemetry instrumentation     |   ✅ `postgrejs-otel`   |   🟡    | ❌ |
| Spans beyond queries and connects |  ✅  |          ❌           |        ❌        |
| Database client metrics           |  ✅ operation and pool  |   🟡    |        ❌        |
| Trace context in the SQL comment  |           ✅           |          🟡           |        ❌        |

What each 🟡 and ❌ means in detail, and how each row was checked, is in the notes under the same table
in the [documentation](https://www.postgrejs.com/docs/getting-started/features#feature-comparison).

## Benchmarks

PostgreJS implements the full PostgreSQL wire protocol from scratch, with no dependency on `pg`/libpq.
[`docs/BENCHMARKS.md`](docs/BENCHMARKS.md) compares it against `pg` (node-postgres) and `postgres` (postgres.js)
across connection setup, simple/prepared queries, mixed-type decoding, bulk fetches, cursor streaming and pool
concurrency, each library run through its own idiomatic fast path. The numbers there are reproducible on your own
machine via `pnpm run bench` against the repo's own
`support/docker/docker-compose.yml` Postgres instance; see [`packages/postgrejs/benchmark/README.md`](./packages/postgrejs/benchmark/README.md) for details.

The same suite runs under Bun via `pnpm run bench:bun`, where it also measures Bun's own built-in `Bun.sql` client as
a fourth library. Those results live in [`docs/BENCHMARKS-bun.md`](docs/BENCHMARKS-bun.md) and are deliberately kept
in a separate report rather than merged into the Node one: GC instrumentation, cursor streaming and binary-format
control all differ enough between the two runtimes that a single table would conflate a library difference with a
runtime difference.

Both reports list libraries in a fixed order rather than fastest-first, and mark every result statistically tied
with the leader rather than bolding a lone winner - several scenarios separate the leading drivers by about a
percent, which is less than the run-to-run spread of the measurement itself.

## Support

You can report bugs and discuss features on the [GitHub issues](https://github.com/panates/postgrejs/issues) page When
you open an issue please provide version of NodeJS and PostgreSQL server.

## Runtime Compatibility

- Node.js >= 22.x
- Bun - the same test suite runs under Bun in CI against PostgreSQL 18 on every push, so Bun is a supported target
  rather than an untested coincidence. (Coverage is collected on the Node matrix only: `c8` instruments V8's
  coverage APIs, which JavaScriptCore doesn't have.)
- Cloudflare Workers - with `nodejs_compat`, and without TLS: the runtime has no way to trust a server
  certificate, so a database behind TLS is reached through Hyperdrive instead. See
  [the Cloudflare Workers guide](https://www.postgrejs.com/docs/guides/cloudflare-workers).
- Browsers - through a WebSocket relay, given as a `ws://` or `wss://` host; encryption is the relay's `wss://`. See
  [the browser guide](https://www.postgrejs.com/docs/guides/browsers).

## License

PostgreJS is available under the [BSD 3-Clause](LICENSE) license.

[npm-image]: https://img.shields.io/npm/v/postgrejs
[npm-url]: https://npmjs.org/package/postgrejs
[downloads-image]: https://img.shields.io/npm/dm/postgrejs.svg
[downloads-url]: https://npmjs.org/package/postgrejs
[ci-test-image]: https://github.com/panates/postgrejs/actions/workflows/test.yml/badge.svg
[ci-test-url]: https://github.com/panates/postgrejs/actions/workflows/test.yml
[coveralls-image]: https://img.shields.io/coveralls/panates/postgrejs/main.svg
[coveralls-url]: https://coveralls.io/r/panates/postgrejs
