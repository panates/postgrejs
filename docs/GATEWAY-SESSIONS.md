# Sessions

How [postgrejs-gateway](GATEWAY.md) keeps a session for each login, and how postgrejs uses it.
The flags that set how long sessions and tokens live are in [GATEWAY.md](GATEWAY.md#running-it).

## Sessions on the proxy

Every login through the proxy opens a session. Just before the first `ReadyForQuery`, the proxy
hands the client a token for it as a `ParameterStatus` named `postgrejs.gateway_token`. While the
connection is open, a fresh token follows every `--token-renewal`. A login that fails gets no
token.

A client that opens another WebSocket with the subprotocols `postgrejs.v1` and
`postgrejs.token.<token>` joins the same session. It still logs in to PostgreSQL as usual, unless
its agent takes [token logins](GATEWAY-AGENT.md#token-logins-on-postgresql-18). The proxy first checks the token, and the role and database of the login against it. A token that is
expired, unknown or for an ended session closes the WebSocket with code `4003`. A token for another
role or database closes it with `1008`. PostgreSQL sees neither.

A client that closes its WebSocket with code `4001` logs out: the proxy ends the whole session and
closes its other connections with `4003`. A session also ends `--session-idle` after its last
connection closes, and `--session-lifetime` after its login, open connections or not.

Without `--state-url` the proxy keeps sessions in its own memory and says so when it starts. Run
one instance then: a second one would not know the first one's sessions, and a restart ends them
all.

With `--state-url postgres://user@host/gateway`, every proxy keeps its sessions and its public key
in that database, so a token from one proxy works on any other. Give the proxies a database of
their own, never the one they relay to; it may sit on the same server. The proxy creates its schema
there at startup, `gateway.sessions` among it. Revoking is plain SQL:
`delete from gateway.sessions where role = 'alice'` closes every connection of alice's sessions on
every proxy. The connection to the state database takes TLS as
[GATEWAY.md](GATEWAY.md#tls-to-the-state-database-and-monitor-urls) says.

A role locked in PostgreSQL itself (`NOLOGIN`, past `VALID UNTIL`, or dropped) cannot tell the
proxy. With `--monitor-url postgres://anyrole@host/db`, a connection to the database the proxy
relays to, the proxy reads `pg_roles` every `--monitor-interval` (default `1m`) and ends the
sessions of such a role, closing their connections with `4003`. With several upstreams each has its
own `monitor_url`, and it ends only the sessions of the databases that upstream takes. Any role will do, since `pg_roles`
is readable by all. Without the flag, such a role keeps its open connections until they close or
its sessions are ended. A changed password is not seen either way: reading it takes a superuser.
An application that changes a password and wants the old sessions gone deletes them from the state
database.

## Sessions in postgrejs

postgrejs keeps the token and presents it by itself; it does not show up in
`connection.sessionParameters`. A `Connection` keeps its token in memory, and so does a `Pool`,
with one token for all of its connections, so they share one session. A connection that presents a
token the proxy refuses, because the session ended while nothing was connected, forgets it and logs
in again without one.

A reloaded page starts with no token and so opens a new session. To keep the session across a
reload, keep the token somewhere that outlives the page, with `gatewayTokenStore`:

```ts
const db = new Connection({
  host: 'wss://gateway.example.com',
  user: 'alice',
  password,
  gatewayTokenStore: {
    get: () => sessionStorage.getItem('pg-token') ?? undefined,
    set: token =>
      token
        ? sessionStorage.setItem('pg-token', token)
        : sessionStorage.removeItem('pg-token'),
  },
});
```

Any script that runs in the page can then read the token, an injected one included. Whether that
is acceptable is the application's call.

`close({ logout: true })` on a `Connection` or a `Pool` closes with `4001`, so the proxy ends the
session, and forgets the token. The other connections of the session then close with a
`ConnectionLostError` whose `sessionEnded` is `true`; an application can take that as a sign to
show its login screen again.

A connection that drops stays closed unless the configuration has a `reconnect` hook. The hook is
told the attempt number, the error, and whether a transaction was open, and returns a delay in
milliseconds or `false`:

```ts
const db = new Connection({
  host: 'wss://gateway.example.com',
  user: 'alice',
  password,
  reconnect: ({ attempt, inTransaction }) =>
    inTransaction || attempt > 5 ? false : attempt * 1000,
});
db.on('reconnect', ({ attempt }) => {
  // A new PostgreSQL session: temporary tables, prepared statements and
  // SET values are gone. listen() subscriptions were sent again.
});
```

The connection then logs in again with the token, into the same gateway session, and emits
`reconnect`. Queries that were running when the connection dropped have already failed, and an
open transaction is lost; postgrejs never replays either. The hook is not called after `close()`,
for a `connect()` that failed, or when the gateway ended the session. Connections handed out by a
`Pool` do not use it, since the pool replaces a lost one; the pool's `listen()` connection does,
and the pool emits `reconnect` too. The hook works the same with an ordinary TCP host.
