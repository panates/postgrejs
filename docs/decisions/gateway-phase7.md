# Gateway phase 7: logging in with an access token

Status: decided on 2026-12-07, and built the same day (see "Built so far"). As in the earlier
phase pages, each section first describes the problem and then what was chosen and why. The list at the end records the decisions themselves.

## What phase 7 delivers, and what it does not

Since phase 5, every login after a session's first one can do without the password. The first
login cannot: it is SCRAM between the browser and PostgreSQL, so the page has to be given the
role's password, by the user or by the application. Many applications will not hand a database
password to a browser at all, and an application that already signs its users in has no wish to
ask them for a second password.

Phase 7 lets the first login present an **access token** instead. The proxy checks the token,
maps it to a role, and logs in as that role through phase 5's token route, so PostgreSQL runs the
backend as the real role and no password exists anywhere in the browser. From then on the session
is like any other: it has a gateway token, reconnects with it, and ends the same ways.

The access token comes from one of two places:

- **The application's identity provider**, as an OpenID Connect JWT: Keycloak, Auth0, Entra ID or
  anything else that publishes a JWKS. The user signs in to the application as usual, and the
  application passes the token it already holds to postgrejs.
- **The proxy itself**, as a long-lived token made for one role, for setups with no identity
  provider: a kiosk, an internal tool, a script.

What phase 7 does not cover:

- **Servers before PostgreSQL 18, and classic mode.** Logging in as a role without its password
  needs the `oauth` method and a validator that knows the proxy's tickets, which means an agent or
  the extension (phase 5). gateway.md already rejected the alternative, a gateway role plus
  `SET ROLE`: the user can `RESET ROLE` back. Keeping every role's password in the proxy's own
  secrets would work, but it turns the proxy into a password vault, so it is left out (see "Set
  aside"). A login with an access token to a database that no agent with token logins serves gets
  `28000`, and the log says why.
- **Mapping one identity onto a role it did not name.** The token names the role, through a claim
  or the token's own record. The proxy checks that name against an allowlist; it does not invent
  one.

## Presenting the token

A browser cannot set an `Authorization` header on a WebSocket, so phase 3 put the gateway token in
a subprotocol. An identity provider's JWT is a poor fit there: it often runs to a kilobyte or two,
and a large header is the first thing a load balancer between the browser and the proxy truncates
or refuses.

Proposed: the client sends the access token as a `StartupMessage` parameter,
`postgrejs.access_token`. The proxy already reads the startup whole before it connects anywhere
(phase 3), so the token is checked before any server sees the connection, and the proxy takes the
parameter out before the message goes on. PostgreSQL allows a startup message of up to 10,000
bytes, which leaves room for any token an identity provider issues.

The `user` in the same message may be left empty. The proxy fills in the role the token maps to.
If the client did name a role and it is a different one, the login gets `28000`: a client that
asked for `alice` and would silently be `bob` is a bug nobody should have to find in production.

## Identity provider tokens

```toml
[[access.oidc]]
issuer = "https://login.example.com/realms/shop"
audience = "postgrejs"
role_claim = "pg_role"
roles = ["shop_*"]
databases = ["shop"]
```

- **The signature.** The proxy reads the issuer's discovery document
  (`<issuer>/.well-known/openid-configuration`), takes its `jwks_uri`, and keeps the keys in memory.
  It fetches them again every hour, and on a `kid` it does not know, at most once a minute so that
  a client sending made-up `kid`s cannot make it hammer the provider. `RS256`, `ES256` and `EdDSA`
  are accepted. `none` and the `HS*` family are refused, whatever the header says.
- **The claims.** `iss` must equal `issuer`, `aud` must contain `audience`, and `exp` and `nbf` are
  checked with a minute of leeway for clock skew.
- **The role** is the value of `role_claim`, `sub` by default. It must match one of `roles`, which
  takes exact names and `*` patterns. A provider whose user names are not role names gets a claim
  added for the purpose; Keycloak and Auth0 both do this with a mapper or an action.
- **The database** must be one of `databases`, `*` for any.

Several `[[access.oidc]]` blocks can sit side by side; the token's `iss` picks one.

## Tokens the proxy makes

```bash
postgrejs-gateway access-token kiosk shop --expires 90d
```

This prints a token, `pgat_` and 43 characters of base64url, and the line to add to the file
`[access] tokens_file` names (`--access-tokens-file`, `PGGATEWAY_ACCESS_TOKENS_FILE`). As with
agents' registration keys, the file holds only the SHA-256 of each token, so it leaks nothing:

```
# sha256 of the token                                              role   databases        expires
5c1e7a...9d  kiosk  shop,accounting  2027-03-07
```

The databases are separated by commas, `*` for every one. The date is the last day the token works,
in UTC, and may be left out.

A token is revoked by deleting its line and sending the proxy `SIGHUP`, which also ends the
sessions it opened. Every proxy needs the same file, as with registration keys. A table in the
state database would spare that, but it would make tokens depend on `--state-url`, which a single
proxy does not need; it can come later without changing the token's format.

## Whom a token may become

A token is a credential for whoever holds it, and an identity provider's tokens are handed around
far more freely than database passwords are. So an access token never logs in as a role that is a
superuser or has `REPLICATION` or `BYPASSRLS`, whatever the allowlist says. A role that needs one
of those attributes keeps logging in with its password.

The agent checks the role, once for each login, before it keeps the login's ticket. The proxy
marks a login that presented an access token with `postgrejs.access_login` beside the ticket, and
the agent takes the mark out and asks `pg_roles` through its monitor URL. It refuses the login
with `28000` when the role:

- is a superuser or has `REPLICATION` or `BYPASSRLS`, or can `SET ROLE` to a role that does. None
  of the three is inherited, so `SET ROLE` is the only way to them;
- is a member of `pg_execute_server_program`, `pg_read_server_files` or `pg_write_server_files`,
  which are inherited, and each of which is a way to a superuser.

A check that fails, the server unreachable or slow, refuses the login as well. An agent says in
its `hello` that it checks, `access_logins`, and the proxy sends access token logins only to such
an agent. With none serving the database, the client gets `28000`.

The first design had the agent report the excluded roles and the proxy refuse them. It changed
while step 3 was built: a list sent ahead of time is stale the moment a role is altered, and
"can become" depends on the role being asked about, so the agent would have had to send every
role's answer. Checking at the login is one query and always current.

## The exchange

1. The browser connects with `postgrejs.access_token` in its startup and no gateway token.
2. The proxy checks the token as above and finds the role. Any failure ends here with `28000` and
   a log line that names the reason, never the token.
3. It picks an agent that serves the database and offers token logins. There is none: `28000`.
4. It issues a phase 5 ticket and opens a stream with the startup, the role filled in, the access
   token taken out and `postgrejs.ticket` added. From here on it is phase 5's exchange, step 3
   onwards.
5. At the first `ReadyForQuery` the proxy opens the session, as for a SCRAM login, and the client
   gets its gateway token. The log line says how the login was made: `logged in as kiosk to shop
   with an access token`.

Phase 5 falls back to SCRAM when the token route fails. Here there is no password to fall back
to, so the login fails with `28000`, and the warning phase 5 already logs says why.

## The session's life

An identity provider's token lives minutes, a session hours. Proposed: the session does not end
when the access token expires. Its idle time and lifetime are the ones every session has, and an
application that wants a user's sessions gone when they are signed out ends them itself, with
`close({ logout: true })` or a `DELETE` in the state database. The alternative, a session that dies
with its token, would close a user's connections in the middle of their work every few minutes.

## The driver

A new connection option, `accessToken`, a string or a function returning one, synchronously or
not. postgrejs calls the function for every login that has no live gateway token: the first one, and
any after the session ended. An application that holds a provider's token refreshes it there.

postgrejs sends the parameter only to a `ws://` or `wss://` host. With any other host the option is
an error. PostgreSQL would not refuse the parameter: a dotted name is a custom setting, so the
server would keep the token as one, readable with `SHOW` for the whole session. With
`accessToken` set, `password` is not asked for; `user` may be left out.

## Set aside

- **Each role's password in the proxy's secrets**, for classic mode and older servers. It would make
  access tokens work everywhere, at the cost of a proxy that holds every password of every role it
  serves, and that ends up in every backup of its configuration.
- **The identity provider's token straight to PostgreSQL 18.** PostgreSQL could validate it with
  a validator module that checks the provider's JWKS. It would need such a module on every server,
  maintained per provider, and it would not cover the proxy's own tokens. The ticket route already
  exists and keeps the token itself away from the server.
- **The access token in a subprotocol**, beside the gateway token. A large header is the first thing
  a balancer or a CDN breaks.

## Built so far

Step 1: the proxy's own tokens, the `[access]` section and `access-token`, and the login through
the ticket route. A login with a gateway token as well as an access token rejoins the gateway
token's session; the access token is taken out all the same.

A reload ends the sessions opened with a token that is gone only on the proxy that opened them.
The proxy remembers which token opened a session in its memory, not in the state database, so
with several proxies a session opened on another one keeps running until it ends the usual way.
Recording the token's hash in the state database would close that gap; it is left for when the
tokens move there as well.

A reconnect with the gateway token of a session opened with an access token goes to an agent that
takes token logins when one serves the database, since the session has no password to fall back
to.

Step 2: identity provider tokens. A token that starts with `pgat_` is looked up in the file and
nowhere else; a JWT goes to the issuer its `iss` names, and an `iss` that is not configured is
refused without a request to anyone. The rest is as "Identity provider tokens" above, with these
details:

- The discovery document's `issuer` must be the configured one, byte for byte, and only its
  `jwks_uri` is fetched. A token's `jku`, `x5u` and `jwk` headers are not read, and one with `crit`
  is refused.
- A key's `alg`, when the key set gives one, must be the token's, and the key's type must fit the
  algorithm. Keys for `enc` are passed over.
- The role claim must be a string of 1 to 63 bytes with no NUL. PostgreSQL cuts a longer name
  short, past what the patterns were asked about, and a NUL would end the startup parameter and
  start another.
- The keys are fetched in the background, at start and then every hour, so a login with a known
  `kid` never waits on the network. Fetches from one issuer stay a minute apart, whatever asks
  for them, a failed one included, so while a provider is down its tokens get `28000` at once.
- Requests go over `https://` only, checked against the issuer's own `ca_file` or the system's
  certificates; they follow no redirect and read at most 1 MiB. Plain `http://` is allowed to
  this machine, for the tests. A proxy on a system with no certificates of its own, such as a
  bare container image, does not start until each issuer has a `ca_file`.
- A session opened with such a token is not tied to the token file, so a reload leaves it alone.
- `[[access.oidc]]` takes effect at a restart: a reload reports that it changed and keeps the
  issuers it has, with their keys.

Step 3: the excluded roles, as "Whom a token may become" above. Its limits:

- The check runs when the access token logs in. A reconnect with the session's gateway token is
  not checked again, so a role made a superuser after the login keeps its session until it ends.
- Between the check and the login the role could be altered. The window is the length of one
  login, and closing it would take a check inside the server, in the validator module.
- Each access token login opens one connection through the monitor URL, closed when the query
  answers.
- An agent older than step 3 says nothing about `access_logins`, so it gets no access token
  logins at all, rather than ones it would not check.

Step 4: the driver's `accessToken`, as "The driver" above. A string or a function; the function
is asked at each login that presents no gateway token, so a login that joins a session does not
ask for it, and one whose gateway token was refused asks again. With `accessToken` set, `user`
is only what the configuration gives: `PGUSER` and the `postgres` default would name a role the
token is not for. The proxy, for its part, gives a login that joins a session with its gateway
token and names no role the session's role; before step 4 it refused one, which closed every
reconnect of a driver that left `user` out. `pnpm run test:gateway:access` runs the suite as
`test:gateway:token` does, with the WebSocket tests logged in as the plain role
`postgrejs_test_access` with a token the proxy made, and no password; CI runs it in the gateway
job after the token logins.

Step 5: the guide. Logging in with an access token is in
[GATEWAY-SESSIONS.md](../GATEWAY-SESSIONS.md#logging-in-with-an-access-token), the agent's part in
[GATEWAY-AGENT.md](../GATEWAY-AGENT.md#token-logins-on-postgresql-18), and the flag and the
configuration in [GATEWAY.md](../GATEWAY.md). The documentation site is synced from these by
hand.

## Order of work

Each step is one commit after the user approves it, as in the earlier phases.

1. The proxy: `[access]` configuration, `tokens_file` and `postgrejs-gateway access-token`,
   reading `postgrejs.access_token` from the startup, and a login through the ticket route without
   a session behind it. Tested with the proxy's own tokens against a fake agent and a fake server.
2. Identity provider tokens: discovery, the JWKS cache and its rate limit, the claim checks.
   Tested against a local JWKS server in the Rust tests, with a rotated key, an unknown `kid`, an
   expired token and a refused algorithm.
3. The excluded roles: the agent checks each access token login's role and refuses an excluded
   one.
4. The driver: `accessToken`, refused with a TCP host. `pnpm run test:gateway:access` runs the
   suite through the proxy and an agent, logging in with an access token and never a password.
5. The guide (`docs/GATEWAY-SESSIONS.md` and `docs/GATEWAY-AGENT.md`), gateway.md, and the site.

## Decided

The user decided the first two on 2026-12-07 and accepted every other proposal on this page the
same day:

1. **Both sources:** tokens from the application's identity provider, and tokens the proxy makes.
2. **Only through an agent on PostgreSQL 18:** no passwords kept in the proxy for classic mode or
   older servers.
3. **Presenting the token:** a `StartupMessage` parameter, `postgrejs.access_token`, which the proxy
   takes out. `user` may be empty; a role other than the token's gets `28000`.
4. **Identity provider tokens:** one block per issuer, keys from its JWKS refreshed hourly and on an
   unknown `kid` at most once a minute, `RS256`, `ES256` and `EdDSA` only, and the role from a claim
   checked against an allowlist.
5. **The proxy's tokens:** `postgrejs-gateway access-token`, hashes in `[access] tokens_file`,
   revoked by deleting the line and `SIGHUP`.
6. **Excluded roles:** never a superuser, nor a role with `REPLICATION` or `BYPASSRLS`. Decided as
   "the agent reports them"; while step 3 was built, the same day, it became a check by the agent
   at each login, as "Whom a token may become" explains. The check also refuses a role that can
   become one of those, and a member of the three roles that reach the server's files and
   programs.
7. **The session's life:** it does not end with the access token.
8. **The driver:** `accessToken`, a string or a function, refused with a host that is not `ws://` or
   `wss://`.
9. **Timing:** first planned for 1.1.0, after the gateway's 1.0.0; on 2026-12-07 moved into 1.0.0,
   the gateway's first release.
