# Developer Documentation

Thanks for taking the time to contribute to `postgrejs`!

## Getting Started

1. Clone the repository and install dependencies:

   ```bash
   git clone https://github.com/panates/postgrejs.git
   cd postgrejs
   pnpm install
   ```

2. Node.js `>=22.0` is required (see `engines` in `package.json`).

3. Base your branch on, and open your pull request against, `dev` - `main`
   only receives releases.

## Repository Layout

This is a pnpm workspace. The driver is `packages/postgrejs/` (its `src/`,
`test/` and `benchmark/`), and `packages/otel/` holds the OpenTelemetry
instrumentation. All packages are released together under one version. Run
every command below from the repository root: the test, lint and build
configuration lives there and covers all packages at once.

`gateway/` is a Rust workspace with the WebSocket proxy and its agent. Working
on it needs a Rust toolchain with `clippy` and `rustfmt`
([rustup](https://rustup.rs)). `rman run lint` runs clippy and
`cargo fmt --check` there, and `pnpm run test:gateway` builds the proxy and
runs the test suite with the WebSocket tests going through it.
`pnpm run test:gateway:tls` does the same over `wss://`, with a self-signed
certificate it makes with `openssl`, and `pnpm run test:gateway:agent` with no
upstream, `postgrejs-agent` relaying every session to the server. The Rust
tests that need a server read its `host:port` from `PGGATEWAY_TEST_PG`.
`gateway/validator/` holds the OAuth validator module for PostgreSQL 18 and 19,
in C.
Its tests need it loaded into a server that can reach the agent's Unix socket,
which Docker Desktop cannot pass from a Mac into a container, so
`gateway/validator/docker-test.sh` runs the Rust tests on Linux beside such a
server, all in one throwaway container. Its arguments go to `cargo test`.
`pnpm run test:gateway:token` runs the suite through the proxy and an agent
that takes token logins through that module. It reads the same
`PGGATEWAY_TEST_TOKEN_ROUTE` and `PGGATEWAY_TEST_VALIDATOR_*` variables as the
Rust tests, so it needs such a server too.
`pnpm run test:gateway:access` does the same, and the WebSocket tests log in
with an access token the proxy made, for the plain role
`postgrejs_test_access`, which the suite creates when it is missing.
`gateway/validator/docker-suite.sh` sets up such a server in a container and
runs `test:gateway:access` there, or `test:gateway:token` when its first
argument is `token`; the arguments after that go to mocha.
`gateway/crates/extension/` is the agent as a background worker inside
PostgreSQL 18 or 19, built with pgrx. It is not one of the workspace's default
members, so `cargo build`, `cargo test` and `rman run lint` leave it out. It
builds with `cargo build -p postgrejs-agent-extension` where
`PGRX_PG_CONFIG_PATH` names a PostgreSQL 18 `pg_config` and libclang is
installed; for 19, add `--no-default-features --features pg19`. `gateway/crates/extension/docker-test.sh` builds it, preloads it into
a server and runs its tests, all in one throwaway Linux container.
`pnpm run test:gateway:extension` runs the suite through the proxy and that
worker, with token logins through the extension's own validator. It needs a
local server that preloads the extension and sends `PGGATEWAY_TEST_TOKEN_ROUTE`
to it, and it changes the worker's settings with `ALTER SYSTEM` as `PGUSER`,
so that role must be a superuser. `gateway/crates/extension/docker-suite.sh`
sets all of that up in a container and runs it. The four `docker-*.sh` scripts
use PostgreSQL 18, or 19 with `PG_MAJOR=19` in the environment.

## Development Workflow

Before opening a pull request, make sure the following all pass locally
(CI runs the same checks):

```bash
rman lint             # ESLint
rman check            # circular-dependency check
pnpm run typecheck    # type-check without emitting
pnpm test             # test suite
```

## Code Style

Formatting is handled by [Prettier](https://prettier.io) and applied
automatically on commit via a Husky pre-commit hook, so you don't need to
format manually - though you can with `rman format`. Linting is done
with ESLint (`rman lint`); the project builds with zero warnings
allowed, so fix anything it flags before pushing.

## Testing

**Every change - a new feature, a bug fix, a refactor - must come with a
test, and the code it touches must be covered.** A pull request that adds
or changes behavior without a corresponding test won't be merged.

### Run the test suite

1. You must spin up a postgres database on your local machine that allows for trusted (i.e. passwordless) authentication. The database should be running on localhost at port `5432` (the standard postgres port).

    You may choose to (but not are not required to) use docker for this purpose by running the below.

    ```bash
    docker compose -f support/docker/docker-compose.yml up
    # or this to run in the background
    docker compose -f support/docker/docker-compose.yml up --detach
    ```

2. Execute the test suite with: `pnpm test`

3. To check code coverage locally the same way CI does, run `pnpm run citest`.

### Optional: SCRAM/MD5 login and channel-binding tests

A handful of tests exercise SCRAM-SHA-256, its channel-binding variant, and
the (deprecated but still supported) MD5 auth method - they need a real
non-trust user for each, so they `this.skip()` themselves when the
environment doesn't have one. CI always sets this up (see
`.github/workflows/test.yml`); to get the same coverage locally:

1. Add a rule for each user to your server's `pg_hba.conf` (see
   `packages/postgrejs/test/_support/pg_hba.conf` for a ready-made example) - above the
   blanket `trust` rules, since `pg_hba` takes the first line that
   matches. The channel-binding tests also need `ssl=on` and a server
   certificate (see `support/docker/docker-compose.yml`'s own comments for that
   part).

   ```
   hostssl all  postgrejs_test_scram  all  scram-sha-256
   host    all  postgrejs_test_scram  all  scram-sha-256
   host    all  postgrejs_test_md5    all  md5
   ```

2. Create the two roles, each with its own password (the tests use the
   username as the password too):

   ```sql
   create role postgrejs_test_scram login password 'postgrejs_test_scram';
   set password_encryption = 'md5';
   create role postgrejs_test_md5 login password 'postgrejs_test_md5';
   ```

3. Reload (`select pg_reload_conf();` or restart the server) and run the
   suite with both env vars set:

   ```bash
   LOGIN_SCRAM=postgrejs_test_scram LOGIN_MD5=postgrejs_test_md5 pnpm test
   ```

## Commit Messages

Commits follow the `<type>: <description>` convention already used
throughout the project's history (`fix:`, `feat:`, `test:`, `refactor:`,
`chore:`, `docs:`, ...). `CHANGELOG.md` is generated from these on release,
so sticking to the format keeps it meaningful.

## Pull Requests

- Target `dev`.
- CI runs the lint, circular-dependency, compile and test checks across a
  matrix of Node.js and PostgreSQL versions - passing `rman lint`,
  `rman check` and `pnpm test` locally first saves a round trip.
- Keep pull requests focused on one change; unrelated cleanups belong in
  their own PR.

## Benchmarks

Benchmark scenarios live under `packages/postgrejs/benchmark/`; see `docs/BENCHMARKS.md` for
the current results and that directory's `README.md` for how to run a scenario
yourself (`pnpm run bench -- --scenario=<name> --lib=<name>`). Only run
these if your change could affect performance - they aren't part of the
regular test suite.

## Code of Conduct

This project follows the [Code of Conduct](CODE_OF_CONDUCT.md). By
participating, you're expected to uphold it.

By contributing, you agree that your contributions will be licensed under
the project's [BSD-3-Clause license](LICENSE).
