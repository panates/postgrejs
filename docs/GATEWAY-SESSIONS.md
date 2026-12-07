# Sessions

How [postgrejs-gateway](GATEWAY.md) keeps a session for each login, how postgrejs uses it, and how
a session's first login can present an access token instead of a password. The flags that set how
long sessions and tokens live are in [GATEWAY.md](GATEWAY.md#running-it).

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

## Logging in with an access token

A session's first login normally answers PostgreSQL's password request, so the page needs the
role's password. With an access token it does not: the client presents the token, the proxy
checks it and finds the role, and the login goes through the agent's
[token route](GATEWAY-AGENT.md#token-logins-on-postgresql-18), where PostgreSQL lets it in as that
role. No password is asked for or sent. From then on the session is like any other: it has a
gateway token, its other connections join with that, and it ends the same ways. It does not end
when the access token expires.

It needs PostgreSQL 18 behind an agent that takes token logins and checks the token's role
([below](#the-roles-a-token-may-not-become)), which every agent from the gateway's 1.0.0 on does. A login with an access token to a
database no such agent serves gets `28000`, as does any token the proxy refuses; the proxy's log
says why, and never shows the token. A login that names no database goes to the one named like the
token's role, as PostgreSQL's own default does.

The token comes from one of two places.

### Tokens the proxy makes

For a kiosk, an internal tool or a script, with no identity provider:

```bash
postgrejs-gateway access-token kiosk shop accounting --expires 90d
```

This prints the token, `pgat_` and 43 more characters, and then the line that admits it. The
token goes to the application. The line goes into the file `--access-tokens-file`
(`PGGATEWAY_ACCESS_TOKENS_FILE`, or `tokens_file` under `[access]` in the configuration file)
names:

```
# sha256 of the token                                              role   databases        expires
5c1e7a...9d  kiosk  shop,accounting  2027-03-07
```

The file holds the token's SHA-256 and not the token, so it leaks nothing. The databases are
separated by commas, `*` for every one. The date is the last day the token works, in UTC; without
`--expires` there is none.

To revoke a token, delete its line and send the proxy `SIGHUP`. The proxy reads the file again and
ends the sessions it opened with a token that is no longer there. With several proxies, each needs
the same file, and each ends only the sessions it opened itself.

### Tokens from an identity provider

When the application already signs its users in with OpenID Connect (Keycloak, Auth0, Entra ID or
any provider that publishes its keys), the token the application holds can log in directly. One
`[[access.oidc]]` block in the configuration file for each issuer:

```toml
[[access.oidc]]
issuer = "https://login.example.com/realms/shop"
audience = "postgrejs"
role_claim = "pg_role"
roles = ["shop_*"]
databases = ["shop"]
```

- The token's `iss` picks the block. A token from an issuer with no block is refused without a
  request to anyone.
- The proxy reads the issuer's discovery document, then the keys its `jwks_uri` names, and keeps
  them in memory. It fetches them again every hour, and when a token names a `kid` it does not
  know, in which case that login waits for the fetch. Fetches from one issuer stay a minute apart,
  failed ones included, so a token with an unknown `kid` in between is refused at once. Only
  `RS256`, `ES256` and `EdDSA` are accepted.
- `aud` must contain `audience`, and `exp` and `nbf` are checked with a minute of leeway.
- The role is the claim `role_claim` names, `sub` when it is left out. It must match one of `roles`,
  which takes exact names and `*` patterns. A provider whose user names are not role names can add
  a claim for this; Keycloak does it with a mapper and Auth0 with an action.
- `databases` lists the databases a token may log in to, or `["*"]` for every one.
- The issuer must be `https://`. `ca_file` names the certificates to check it against when the
  system's are not the right ones, or when the system has none, as in a bare container image,
  where the proxy refuses to start without it.

A change to `[[access.oidc]]` takes effect when the proxy restarts. On `SIGHUP` it says the blocks
changed and keeps the ones it has.

### The roles a token may not become

An access token is a credential for whoever holds it, and an identity provider's tokens are passed
around more freely than database passwords. So the agent refuses an access token's login, with
`28000`, when its role:

- is a superuser, or has `REPLICATION` or `BYPASSRLS`;
- can `SET ROLE` to a role that is or has one of those;
- is a member of `pg_execute_server_program`, `pg_read_server_files` or
  `pg_write_server_files`.

The agent asks `pg_roles` through its monitor URL at each such login. If it cannot ask, the login
is refused as well. A role that needs one of those attributes logs in with its password.

The check runs when the token logs in. A reconnect with the session's gateway token is not checked
again, so a role made a superuser later keeps its open session until it ends.

### In postgrejs

`accessToken` takes the token, or a function that returns one:

```ts
const db = new Pool({
  host: 'wss://gateway.example.com',
  database: 'shop',
  accessToken: () => auth.getAccessToken(),
});
```

postgrejs calls the function at every login that has no gateway token to present: the first one,
and the next one after the session ended. A connection that joins the session does not call it.
That makes the function the place to refresh a provider's token, which lives minutes where a
session lives hours.

`user` can be left out, and the proxy fills in the token's role. A `user` that names another role
gets `28000`. With `accessToken` set, `PGUSER` is not read and `user` has no `postgres` default.
`password` is not needed.

postgrejs sends the token only to a `ws://` or `wss://` host, and `connect()` throws with any
other. A PostgreSQL server would not refuse it: it would keep the token as a setting for the whole
session, where `SHOW` reads it.
