# Logs, metrics and health checks

What [postgrejs-gateway](GATEWAY.md) and [postgrejs-agent](GATEWAY-AGENT.md) report about
themselves.

## Logs

The proxy prints the address it listens on, and one line for each connection opened and closed.
It also logs how each login ended, with the role and the database, as
`connection 3 logged in as alice to shop, session <id>` or
`connection 3 login as alice to shop failed`.

`--log-format json` writes each log line as a JSON object instead, with the event's name and its
facts as fields (`event`, `connection`, `role`, `database`, `session`) and the sentence in `msg`.
`--log-level` (`error`, `warn`, `info` or `debug`, default `info`) sets the least severe event
written. The agent takes the same two options, as `PGAGENT_LOG_FORMAT` and `PGAGENT_LOG_LEVEL` in
its environment.

## Metrics and health checks

```toml
[metrics]
listen = "127.0.0.1:9090"
```

`listen` (`--metrics-listen`) opens a port of its own, over plain HTTP, apart from the one browsers
use. Keep it off the internet: on the loopback address, or on an address only the cluster reaches.
Without it the proxy serves no metrics. It answers three paths:

- `/metrics`, in Prometheus' text format.
- `/healthz` answers `200` whenever the process does. Point the check that restarts a hung proxy at it.
- `/readyz` answers `503` with the reason when the proxy should get no new connections: it has been
  told to stop and is handing its agents over, or its state database does not answer within two
  seconds. A load balancer checks this one.

What the proxy reports:

| Metric | What it counts |
| --- | --- |
| `postgrejs_gateway_connections` | WebSocket connections open now |
| `postgrejs_gateway_relayed_bytes_total{direction}` | Bytes relayed `to_server` and `to_client` |
| `postgrejs_gateway_sessions` | Sessions in this proxy's memory |
| `postgrejs_gateway_agents` | Agents with a tunnel open to this proxy |
| `postgrejs_gateway_handshakes_refused_total{limit}` | Connections dropped by a [rate limit](GATEWAY.md#limits), `per_address` or `in_all` |
| `postgrejs_gateway_connections_refused_total{limit}` | Connections dropped by a [cap on open connections](GATEWAY.md#limits), `per_address` or `in_all` |
| `postgrejs_gateway_certificate_expiry_timestamp_seconds{listener}` | When the certificate of `relay` and of `agents` expires, in Unix seconds |
| `postgrejs_gateway_events_total{event}` | Every event in the log, by its name in `json` format: `login`, `login_failed`, `role_limited`, `origin_refused`, `token_refused` and the rest |
| `postgrejs_gateway_info{version}` | Always 1; the version is the label |

`postgrejs_gateway_events_total` counts every event, including those the log level leaves out.
An alert on certificates is
`postgrejs_gateway_certificate_expiry_timestamp_seconds - time() < 14 * 86400`. No label holds a
role, a database or a client's address.

The agent binary takes the same option, `--metrics-listen` (`[metrics] listen` in its file,
`PGAGENT_METRICS_LISTEN`). Its `/readyz` answers `200` while a tunnel to at least one proxy is
open. It reports `postgrejs_agent_tunnel_up{gateway}`, 1 or 0 for each proxy it dials,
`postgrejs_agent_connections`, `postgrejs_agent_relayed_bytes_total{direction}` (`to_server`,
`to_proxy`), `postgrejs_agent_events_total{event}` and `postgrejs_agent_info{version}`. The [agent
inside PostgreSQL](GATEWAY-AGENT.md#the-agent-inside-postgresql) serves none: PostgreSQL itself is what is watched there.

A change to `listen` takes a restart.
