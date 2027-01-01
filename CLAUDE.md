## Project Orientation

`postgrejs` is a from-scratch PostgreSQL wire-protocol client for Node.js/TypeScript - no `libpq`, no native
bindings. See README.md's "Why PostgreJS?" section for the pitch and `docs/BENCHMARKS.md` for performance data
against `pg` and `postgres.js`.

The repository is a pnpm workspace with lockstep versioning (one version, one `v*` tag for both npm
packages, see `.rmanrc.yml`), plus the gateway's Rust workspace on a version line of its own
(`gateway-v*` tags, from 1.0.0):

- `packages/postgrejs/` - the driver. Its `src/`, `test/` and `benchmark/` sit together because the tests
  import benchmark code. The paths below are relative to this directory.
- `packages/otel/` - `postgrejs-otel`, the OpenTelemetry instrumentation. It subscribes to the driver's
  `diagnostics_channel` tracing channels (`src/tracing.ts`) by name and never imports the driver at runtime; the
  event shapes it reads are restated in its `src/types.ts`, so it type-checks without the driver being built.
- At the root: the shared tooling (`tsconfig-*.json`, `.mocharc.cjs`, `.c8rc.json`, eslint, rman), `docs/`,
  `support/docker/` (the local PostgreSQL), and the README, which rman copies into the driver's build because
  the package has none of its own.
- `gateway/`, a Rust workspace outside the pnpm workspace: the WebSocket proxy `postgrejs-gateway`
  (`crates/proxy`, over the relay in `crates/core`), later an agent, that let a browser reach PostgreSQL.
  rman treats the whole workspace as one package in a version group of its own (`gateway/.rmanrc.yml`);
  its `run` scripts come from `@panates/rman-preset`'s `[platform:cargo]` block, and an override goes
  in that `gateway/.rmanrc.yml`. `.github/workflows/gateway-build.yml` builds
  and attaches a release; `gateway-release.yml` rebuilds one or does a dry run. `gateway-test.yml`
  tests it, only on a push that touches it, so before a release check that workflow's last run on
  `dev` as well as `test.yml`'s.
  What was decided and why is in `docs/decisions/gateway.md`; read it before working on it.

Directory layout of the driver:

- `src/protocol/` - the wire protocol itself: `Backend`/`Frontend` message codecs, `PgSocket` (the connected
  socket plus auth/TLS negotiation), `SmartBuffer`/`BufferReader`.
- `src/connection/` - the public-facing layer: `Connection`, `Pool`, `IntlConnection` (the shared internals
  `Connection`/`Pool` both wrap), `Cursor`, `PreparedStatement`, `Portal`, `CopyToStream`/`CopyFromStream`,
  `LogicalReplication`, `LargeObject`.
- `src/data-types/` - one file per PostgreSQL type, each exporting a scalar `DataType` and its array counterpart
  (`encodeBinary`/`decodeBinary`/`encodeText`/`decodeText`/`isType`, registered in `data-type-map.ts`).
- `src/util/` - parsing/encoding helpers used across the above (array literals, dates, buffers, etc).
- `browser/` - the browser build, outside `src/` so `tsc` does not compile it into the Node build.
  `build.mjs` bundles `src/` with esbuild, minified, and `shims/` stands in for each Node module the
  driver imports and for `src/protocol/workerd-socket.ts`; `rman build` writes the result to
  `build/browser/index.js`, which the package's `browser` export condition points at. A browser
  connects only through a `ws://` or `wss://` host; the user-facing guide is https://www.postgrejs.com/docs/guides/browsers.

Tests mirror this in `test/`:

- `test/A-common/` - pure unit tests, no live connection. Prefer this whenever the code under test doesn't
  actually need a socket: build the wire bytes/fake dependency by hand rather than reaching for a live server.
- `test/B-connection/` - integration tests against a real local PostgreSQL (`support/docker/docker-compose.yml`; see
  CONTRIBUTING.md for the SCRAM/MD5 setup needed for full coverage locally).
- `test/C-data-types/` - one file per data type, round-tripping values through a live connection via
  `_testers.ts`'s `testParse`/`testEncode`.

Every change must come with a test, and the code it touches must be covered - see CONTRIBUTING.md for the full
contributor workflow (lint/compile/test commands, commit message convention, PR checklist).

## Testing Techniques

- **Coverage tool is `c8`, not istanbul.** Use `/* c8 ignore next */` or `/* c8 ignore start */` ... `/* c8 ignore
  stop */` - `/* istanbul ignore next */` is silently not honored here. Even correctly-placed `c8 ignore` comments
  have occasionally been observed not to suppress branch-level reporting on a single line with a ternary/`&&`
  chain; if the coverage number doesn't move after adding one, don't fight it further - just leave a plain
  explanatory comment instead of an ignore directive that isn't doing anything.
- **Classes that wrap a socket/connection** (`CopyToStream`, `CopyFromStream`, `LogicalReplication`, `PgSocket`)
  are best unit-tested directly against a fake stub object (`pause`/`resume`/`sendCopyData`/`execute`/etc. as
  plain functions recording calls) rather than racing real server timing to hit backpressure, mid-stream errors,
  or a dead socket - those are reproducible instantly with a fake and flaky against a real one.
- **PostgreSQL version-gated behavior** must self-skip in CI's matrix (PostgreSQL 12/16/18/19 - see
  `.github/workflows/test.yml`): check `connection.sessionParameters.server_version` and call `this.skip()` from
  a `function () {}` test callback (not an arrow function - `this` binding is required). Known gates already hit:
  `numeric` Infinity/-Infinity needs PG 14+, direct TLS negotiation needs PG 17+.
- **Before assuming a branch is unreachable**, reason through the actual call sites rather than guessing - it's
  easy to be wrong in both directions (a branch that looks defensive can be reachable through a caller you
  haven't checked yet, and vice versa).
- Dead code (an exported method with zero callers anywhere in `src/`) should be confirmed via
  `grep -rn '\.methodName(' src/` and removed rather than tested, unless it's plausibly part of the public API
  surface a consumer could rely on.

## Working in this repo

- Run `git status` before staging/committing. The user works concurrently in their own terminal on this same
  repo sometimes (e.g. local docker setup files) - `git add <specific files>` still commits whatever else is
  already sitting in the index, so an unrelated in-progress change can end up folded into your commit if you
  don't check first.
- Don't run the full benchmark suite (`npm run bench`) unless asked.
- The user's guides live only on the documentation site, `panates/postgrejs-doc`
  (https://www.postgrejs.com/docs). `docs/` here keeps what is not a guide: `docs/decisions/`, the
  `MIGRATION-*.md` notes and the generated `BENCHMARKS*.md`. A change a user would notice needs a
  pull request there as well; this repository is released first, and the site follows it.
- Before pushing, run `rman deps`. If anything has a newer version, upgrade and install it with
  `rman deps -u`, run the tests, and push only once they pass. A dependency that breaks something
  is cheaper to find here than on a branch other people have already pulled, and the upgrade then
  travels with the commits it was tested against rather than arriving later on its own.
- The handoff note for the next session is `.claude/local/handoff.md`, and it lives nowhere else.
  `.claude/local/` is git-ignored, so the note is never committed; a new note replaces the old one.
  Read it first in a new session and check what it says against the code and `git log` - it was
  written before whatever happened since. The same folder holds the findings the sibling-package
  sessions file here - `TASKS.md`, `NOTICES.md` and one file per finding - which used to sit
  directly in `.claude/`. The CLAUDE.md of those packages still names the old path.
- Don't sign commits or pull requests on the assistant's behalf - no `Co-Authored-By: Claude` trailer, no
  "Generated with Claude Code" line. The commit message ends with its own last paragraph.

## Code style

### Comments: TSDoc, and the notes under it

A declaration gets a TSDoc block that answers the caller's question - what it is for, what its
parameters and return mean, what it throws, an example where one earns its place - with
`@param`/`@returns` and every other tag **inside** that block.

`rman lint` checks the TSDoc syntax (`tsdoc/syntax`, from `@panates/eslint-config-ts` 2.5). Write
`@param name - text` with the hyphen, `@defaultValue` (not `@default`) and no `{type}` after
`@param`. Keep a code span on one line. Write a bare `>`, `{` or `}` only inside a code span.

Everything else this codebase writes down - why a thing is the way it is, what was measured, what
was tried and thrown away, which branch cannot currently fire - goes in a plain block comment
**between the TSDoc and the declaration**:

```ts
/**
 * What a caller needs.
 *
 * @param n - How many.
 */
/* Why it is the way it is: the measurement, the alternative that lost,
   the constraint nobody would guess. */
export function take(n: number): void {}
```

A note that is genuinely about the *contract* rather than the implementation is better as the
TSDoc's last paragraph than as a block underneath it. Line comments inside a function body stay
where they are; this is about what sits above a declaration.

Why the order is this way round, and what was measured to settle it:
[docs/decisions/comment-placement.md](docs/decisions/comment-placement.md).

### Prose a person will read

Run `panates:humanize` over anything written for a human reader, without waiting to be asked:
TSDoc and the notes under it, `docs/*.md`, README prose, commit messages, PR bodies, issue
replies. Not identifiers, test titles or config - those need consistency, not a natural voice.
The skill carries its own section for documentation and commit messages, and defers to this file
wherever the two disagree.

One thing is worth repeating here, because documentation is where loosening prose actually costs
something: "Returns the resolved types for the declared parameters" reads more smoothly as
"Handles parameter type resolution" and has stopped saying what the function returns. A sentence
that can only be made to read well by saying less stays as it is.

### Class member order

Declare members in this order, with non-public ones always at the bottom rather than next to the code that uses them:

1. Properties (private, protected, public order)
2. Constructor
3. Getters / setters
4. Public methods
5. Protected methods
6. Private methods

Prefer `protected` over `private`. Use `private` only when a member genuinely must not be reachable by a subclass — `Connection`, `Pool` and `IntlConnection` extend and wrap each other, so sealing a member closes off a real extension point.

### Loops

Hoist loop-invariant work out of the loop condition and body — `for (let i = 0; i < obj.length; i++)` re-reads the property on every iteration. Read it once into a local first:

```ts
const l = arr.length;
let i: number;
for (i = 0; i < l; i++) { ... }
```

The same applies to conditions that don't depend on the loop variable (`level < dim.length - 1`) — lift the whole comparison, not just the property read.

Declaring `let x` inside the loop body costs nothing when no closure captures it, so keep it scoped there.

Why V8 does not hoist these reads by itself: [docs/decisions/loop-hoisting.md](docs/decisions/loop-hoisting.md).

## graphify

This project has a knowledge graph at graphify-out/ with god nodes, community structure, and cross-file relationships.

Rules:
- For codebase questions, first run `graphify query "<question>"` when graphify-out/graph.json exists. Use `graphify path "<A>" "<B>"` for relationships and `graphify explain "<concept>"` for focused concepts. These return a scoped subgraph, usually much smaller than GRAPH_REPORT.md or raw grep output.
- If graphify-out/wiki/index.md exists, use it for broad navigation instead of raw source browsing.
- Read graphify-out/GRAPH_REPORT.md only for broad architecture review or when query/path/explain do not surface enough context.
- After modifying code, run `graphify update .` to keep the graph current (AST-only, no API cost).
