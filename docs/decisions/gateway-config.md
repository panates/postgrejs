# postgrejs-gateway: the configuration file

Status: implemented on 2026-12-05, except the agent sections, which wait for phase 4. What the
code settled that this design left open is under "Settled in the code".

Today the proxy takes thirteen flags, each also readable from a `PGGATEWAY_*` environment
variable. That covers a single proxy in classic mode. A file is needed once the settings stop being
flat: the agent's tunnel and registration keys (phase 4), several upstreams, limits, logging and
metrics. This document fixes the file's shape now, so that the sections added later fit into it
without renaming what is already there.

## Format and location

**TOML.** It is what Rust tools read (`Cargo.toml`, `rustfmt.toml`), it has comments, and it has
no indentation rules to get wrong. `serde` with the `toml` crate reads it into the same structs the
flags fill. YAML was set aside: the `serde_yaml` crate is unmaintained, and YAML's implicit typing
turns `no` and `0755` into something other than a string. JSON has no comments.

**One file, named explicitly**, with `--config <file>` or `PGGATEWAY_CONFIG`. The proxy does
not search `/etc` or the working directory: a file nobody named should not change what a running
proxy does.

**Precedence**, highest first: flag, environment variable, file, built-in default. A container can
then ship a file in its image and override one value per deployment with a variable.

**Strict.** An unknown key is an error that names the key and the file, as a mistyped key in
postgrejs' connection options is. A `version = 1` key at the top lets a later proxy read an older
file and refuse a newer one, the same rule the state database's schema follows.

## The file

Every setting that exists today, with its default:

```toml
version = 1

[listen]
address = "127.0.0.1:8080"
# Page origins allowed to connect. Empty admits no browser; "*" admits every page.
allow_origins = ["https://app.example.com"]
# Load balancers that may name the client, by X-Forwarded-For or, with proxy_protocol, by a
# PROXY protocol header. None by default.
trusted_proxies = ["10.0.0.0/8"]
proxy_protocol = false

[listen.tls]
cert = "/etc/postgrejs-gateway/cert.pem"
key = "/etc/postgrejs-gateway/key.pem"

[certificates]
# How often the certificate files of [listen.tls] and [agents.tls] are read to see whether they
# were renewed.
check_interval = "1m"

[limits]
# Open connections are capped at 10000 and 256 by default; the others have no limit unless set.
connections = 10000
connections_per_address = 256
connections_per_role = 20
handshakes_per_second = 200
handshakes_per_second_per_address = 20

# One table per PostgreSQL server; see "Several upstreams" below.
[[upstream]]
database = "accounting"
address = "10.0.0.5:5432"
monitor_url_file = "/run/secrets/gateway-monitor-accounting"

[[upstream]]
# No database: every database no other upstream names.
address = "10.0.0.6:5432"
monitor_url_file = "/run/secrets/gateway-monitor-main"

[sessions]
token_lifetime = "10m"
token_renewal = "6m"
idle = "30m"
lifetime = "12h"

[state]
# Or url = "postgres://...". Without this section, sessions stay in memory.
url_file = "/run/secrets/gateway-state-url"
# Certificates to check the state database's against; see the gateway's security guide on sslmode.
# ca_file = "/etc/postgrejs-gateway/state-ca.pem"

[monitor]
interval = "1m"
# ca_file = "/etc/postgrejs-gateway/monitor-ca.pem"

[log]
format = "text" # or "json", one object per line
level = "info"  # error, warn, info or debug

[metrics]
# Plain HTTP: /metrics, /healthz and /readyz. None by default.
listen = "127.0.0.1:9090"
```

`[log]` is the one section with no flag behind it yet. It comes with the file, as `--log-format`
and `--log-level` (`PGGATEWAY_LOG_FORMAT`, `PGGATEWAY_LOG_LEVEL`). In `json` every line the proxy
writes today becomes an object with the same facts as fields (`connection`, `role`, `database`,
`session`, `event`), which is what a log collector indexes; `text` keeps today's lines as they are.

Durations are strings with `s`, `m` or `h`, as the flags take them.

### How it maps to the flags

| File                            | Flag                       | Variable                           |
| ------------------------------- | -------------------------- | ---------------------------------- |
| `listen.address`                | `--listen`                 | `PGGATEWAY_LISTEN`                 |
| `listen.allow_origins`          | `--allow-origin`           | `PGGATEWAY_ALLOW_ORIGIN`           |
| `listen.trusted_proxies`        | `--trusted-proxy`          | `PGGATEWAY_TRUSTED_PROXY`          |
| `listen.proxy_protocol`         | `--proxy-protocol`         | `PGGATEWAY_PROXY_PROTOCOL`         |
| `listen.tls.cert`               | `--tls-cert`               | `PGGATEWAY_TLS_CERT`               |
| `listen.tls.key`                | `--tls-key`                | `PGGATEWAY_TLS_KEY`                |
| `certificates.check_interval`   | `--certificate-check-interval` | `PGGATEWAY_CERTIFICATE_CHECK_INTERVAL` |
| `limits.connections`            | `--connections`            | `PGGATEWAY_CONNECTIONS`            |
| `limits.connections_per_address` | `--connections-per-address` | `PGGATEWAY_CONNECTIONS_PER_ADDRESS` |
| `limits.connections_per_role`   | `--connections-per-role`   | `PGGATEWAY_CONNECTIONS_PER_ROLE`   |
| `limits.handshakes_per_second`  | `--handshakes-per-second`  | `PGGATEWAY_HANDSHAKES_PER_SECOND`  |
| `limits.handshakes_per_second_per_address` | `--handshakes-per-second-per-address` | `PGGATEWAY_HANDSHAKES_PER_SECOND_PER_ADDRESS` |
| `upstream`                      | `--upstream`               | `PGGATEWAY_UPSTREAM`               |
| `sessions.token_lifetime`       | `--token-lifetime`         | `PGGATEWAY_TOKEN_LIFETIME`         |
| `sessions.token_renewal`        | `--token-renewal`          | `PGGATEWAY_TOKEN_RENEWAL`          |
| `sessions.idle`                 | `--session-idle`           | `PGGATEWAY_SESSION_IDLE`           |
| `sessions.lifetime`             | `--session-lifetime`       | `PGGATEWAY_SESSION_LIFETIME`       |
| `state.url` or `url_file`       | `--state-url`              | `PGGATEWAY_STATE_URL`              |
| `state.ca_file`                 | `--state-ca-file`          | `PGGATEWAY_STATE_CA_FILE`          |
| `upstream.monitor_url`          | `--monitor-url`            | `PGGATEWAY_MONITOR_URL`            |
| `monitor.interval`              | `--monitor-interval`       | `PGGATEWAY_MONITOR_INTERVAL`       |
| `monitor.ca_file`               | `--monitor-ca-file`        | `PGGATEWAY_MONITOR_CA_FILE`        |
| `log.format`                    | `--log-format`             | `PGGATEWAY_LOG_FORMAT`             |
| `log.level`                     | `--log-level`              | `PGGATEWAY_LOG_LEVEL`              |
| `agents.listen`                 | `--agents-listen`          | `PGGATEWAY_AGENTS_LISTEN`          |
| `agents.advertise`              | `--agents-advertise`       | `PGGATEWAY_AGENTS_ADVERTISE`       |
| `agents.allow_passwordless`     | `--allow-passwordless`     | `PGGATEWAY_ALLOW_PASSWORDLESS`     |
| `agents.registration_keys_file` | `--registration-keys-file` | `PGGATEWAY_REGISTRATION_KEYS_FILE` |
| `agents.tls.cert`               | `--agents-tls-cert`        | `PGGATEWAY_AGENTS_TLS_CERT`        |
| `agents.tls.key`                | `--agents-tls-key`         | `PGGATEWAY_AGENTS_TLS_KEY`         |
| `metrics.listen`                | `--metrics-listen`         | `PGGATEWAY_METRICS_LISTEN`         |

The flags and variables keep their names; nothing that runs today has to change. A flag fills
only the upstream without a `database`: `--upstream 10.0.0.5:5432` and `--monitor-url` mean what
they mean today. Several upstreams need the file.

## Several upstreams

Decided by the user on 2026-12-05: a proxy in classic mode can relay to several PostgreSQL
servers, and picks one by the `database` of each login's `StartupMessage`, which the proxy already
reads before it connects anywhere.

- Each `[[upstream]]` names one `database`, or none. The one without a `database` takes every
  database the others do not name; there is at most one such upstream, and none is needed. Two
  upstreams naming the same database are an error. Names are compared exactly, as PostgreSQL
  compares them.
- A login for a database no upstream takes gets the same `ErrorResponse` PostgreSQL would send,
  `3D000` "database does not exist", and the proxy opens no connection. A client then sees an
  ordinary PostgreSQL error rather than a closed WebSocket.
- A cancel request names no database, only the backend's process id and secret key. The proxy
  learns both from the `BackendKeyData` each server sends at login and keeps which upstream they
  came from, so a cancel goes to the server that holds that backend. A cancel this proxy has no
  record of, because the connection runs on another proxy behind the same name, goes to every
  upstream; a server ignores a key that is not its own, so only the right one acts on it.
- Tokens need no change: a token's `aud` is the database, so it already names the upstream.
- The role monitor is per upstream, since `pg_roles` belongs to one server: each upstream has its
  own `monitor_url` or `monitor_url_file`, and `[monitor]` keeps only the interval. The proxy looks
  each session's role up on the upstream of that session's database.
- Agent mode (phase 4) leaves `[[upstream]]` out: the agents register their databases themselves.
  A proxy with both routes a database to its agent first.

## Secrets

A URL that can carry a password has a `_file` twin, `url_file`, which names a file holding the URL.
That is how Docker and Kubernetes hand out secrets, and it keeps the password out of a file that is
often checked into a repository. Giving both `url` and `url_file` is an error. There is no
`${VARIABLE}` substitution inside the file: the environment variables already cover that case, and
substitution would be a small template language to document and get wrong.

The proxy refuses to start when the configuration file holds a `url` with a password and is
readable by other users, as `ssh` refuses a private key with loose permissions. On Windows the check
is skipped.

## Checking and showing the configuration

- `postgrejs-gateway --check` reads the file, the flags and the variables, reports every error at
  once, and exits without listening. It is meant for CI and for a deploy step before a restart.
- `postgrejs-gateway --print-config` prints the effective configuration as TOML, after precedence,
  with passwords replaced by `***`. It is the answer to "which value won".

## Reloading

On `SIGHUP` the proxy reads the file again and applies what can change without dropping
connections: the TLS certificate and key, `allow_origins`, `trusted_proxies`, `proxy_protocol`,
`[limits]`,
`certificates.check_interval`, `monitor.interval`, the log level, the registration key file and the
agents' certificate. A renewed certificate then needs no restart, which matters with certificates
that live 90 days. Between signals the proxy reads the certificate files every
`certificates.check_interval` and serves a pair that changed, so a renewal needs no signal either
(see "Certificates" below). A change to anything else (`listen.address`, `upstream`, `state`, `sessions`, `metrics`) is reported in the log
as needing a restart and is not applied. A file that no longer parses leaves the running
configuration as it was. Windows has no `SIGHUP`. A proxy that runs as a Windows service reloads
on the ParamChange control instead (`sc.exe control postgrejs-gateway paramchange`, added on
2026-12-07); one run at a prompt there reloads only by a restart.

## Sections for later phases

Reserved names, so that their keys are not taken by something else in the meantime. Until each is
implemented, the proxy refuses the section with a message that says which phase brings it.
`[agents]`, reserved here at first, came with phase 4:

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

`[limits]` and `[metrics]`, reserved here at first, came on 2026-12-06 (see "Limits" and
"Metrics" below). Nothing is reserved now.

## Decided

On 2026-12-05 the user decided that the first version of the file brings both reloading on
`SIGHUP` and the `[log]` section. Without reloading the file would only be another way to write the
flags, and renewing a certificate would still need a restart.

The same day the user chose several upstreams over one, described above.

## Certificates

Decided by the user on 2026-12-06: the gateway issues no certificate itself. An outside tool
issues and renews them (certbot, cert-manager, a company CA), and the gateway notices a renewal on
its own:

- The proxy reads the certificate and key of `[listen.tls]` and of `[agents.tls]` every
  `certificates.check_interval` (`1m`), hashing what the files hold, and serves a pair that changed
  from the next connection on. The contents rather than the time or the size, because Kubernetes
  swaps a secret by switching a symbolic link, and a tool may keep both. A certificate that does
  not go with its key, as halfway through a renewal, is logged and the pair before stays; the
  check after the key arrives serves the new pair.
- The agent reads its `ca_file` the same way (`certificate_check_interval`, or
  `postgrejs_agent.certificate_check_interval` in the extension), and the next tunnel checks the
  proxy's certificate against what it holds. A reload that names another `ca_file` applies it too,
  where it used to need a restart. The open tunnel keeps the certificates it was made with.
- ACME in the proxy was set aside: it would need port 80 or 443, or a DNS provider's API, inside a
  process that otherwise needs neither, and the tunnel's certificate would still come from a file.

## Limits

Decided by the user on 2026-12-06:

- `connections_per_role` is counted by each proxy on its own, in memory. A count shared through
  the state database would bind every proxy's every login to one more round trip and make the
  state database a requirement. A role is counted on each server apart, keyed by the upstream's
  address or the agent's name, as PostgreSQL counts it: on 2026-12-06 the first version, which
  counted a name across every server, was changed to this at the user's choice. It counts from
  the `StartupMessage` until the connection closes, so a login in progress holds a place. One more
  gets `53300`, `too many connections for role "<role>"`, as PostgreSQL words it.
- `handshakes_per_second` caps new connections in all, and `handshakes_per_second_per_address`
  from one address, so that one address cannot use up what everyone shares. Both are token
  buckets that hold a second's worth. A connection over either is dropped as soon as it is
  accepted, before TLS; an HTTP `429` would need the TLS handshake first, which is the cost the
  limit is there to avoid. The log line comes once for each run of dropped connections, not for
  every one.
- The client's address is the TCP peer's, unless the peer is in `listen.trusted_proxies`. Added the
  same day at the user's choice: with `listen.proxy_protocol` such a peer must open every
  connection with a PROXY protocol header (version 1 or 2), read before TLS so that the limits
  still act before the handshake; without it the handshake's `X-Forwarded-For` names the client,
  which suits a balancer that ends TLS itself. Of `X-Forwarded-For` the rightmost address that is
  not a trusted proxy counts, since the client may have written the rest. The agents' listener
  takes no balancer's word: its peers are agents with a key.
- No limit by default, so that an upgrade changes nothing for a proxy already running.
- Changed on 2026-12-07, before the first release, at the user's choice: `connections` caps the
  connections the proxy holds open in all and `connections_per_address` those from one address,
  by default 10000 and 256. A review found that one host could open silent sockets until the proxy
  had no file descriptor left and `accept` failed for everyone; the rates alone, off by default,
  did not stop that. A connection holds its place from accept to close, and one over a cap is
  dropped at accept, as with the rates. Behind a trusted balancer it counts per client once the
  PROXY header or `X-Forwarded-For` names one. These two have a default because without one they
  protect nothing; the 30-second wait for a first request and TCP keepalive on accepted sockets
  (probes after a minute idle) make sure a silent or vanished client gives its place back.

## Metrics

Decided by the user on 2026-12-06:

- The metrics are served on an address of their own, `[metrics] listen`, over plain HTTP, and not
  on the port browsers reach. On that port they would need an origin check, TLS and the limits, and
  anyone on the internet could read them. Without the setting nothing is served.
- Both the proxy and the agent binary serve them. The agent inside PostgreSQL does not: a second
  HTTP port inside the server would be one more thing to secure there, and PostgreSQL is already
  watched on its own.
- `/healthz` answers whenever the process does. `/readyz` answers `503` while the proxy is stopping
  and when its state database does not answer `select 1` within two seconds; for the agent, while
  no tunnel is open.

Settled in the code the same day:

- The text format is written by hand rather than through the `prometheus` or `metrics` crates:
  the proxy reports eight metrics, and hyper, which serves them, is already a dependency.
- Every `event!` is counted by name before the log level is checked, so
  `postgrejs_gateway_events_total` does not change with `log.level`, and refusals that already have
  an event (`role_limited`, `origin_refused`, `token_refused`, `login_failed`) need no counter of
  their own. A refusal by rate does: its event is logged once for each run, so it is counted apart.
- A label takes its values only from a fixed set: an event's name, a listener, a direction, the
  URL of a proxy the agent dials. Never a role, a database or a client's address, which would tell
  anyone who reads the metrics who uses the database and give a series to each of them.
- The certificate's expiry is recorded when it is loaded, at start and on every renewal that
  succeeds, not read from the file at each scrape: after a renewal that fails, the file holds a
  certificate the proxy does not serve.
- An open connection is counted by a guard dropped when the connection ends, since a connection
  can end at many places. The agent counts its bytes as they pass, so a connection
  that ends in an error is counted too.

## Settled in the code

- A file without `version` is refused, not read as version 1. The key costs one line, and a file
  that has it can be told apart from one written for a later proxy.
- "Readable by other users" means readable by the group or by everyone (`mode & 0o044`). A file
  with a URL that carries no password may be readable by anyone.
- `--check` reports the file's syntax errors alone, since nothing past a file that does not parse
  can be checked; once it parses, every other error is reported together.
- A reload reads the certificate files again even when their names have not changed, which is what
  renewing a certificate in place needs. It cannot turn TLS on or off: clients would have to change
  the scheme they connect with, so that is logged as needing a restart, as is `log.format`, which a
  log collector reading the stream would not expect to change halfway.
- A cancel request the proxy has no record of goes to every upstream at once. The client hears
  nothing back either way, so the proxy closes its WebSocket once every server has hung up, and
  reports a failure only when no server could be reached.
- The relay learns each backend's key by keeping the body of the server's `BackendKeyData` as it
  passes, up to 512 bytes: protocol 3.2's key is at most 256.

## Open questions

None at the moment.
