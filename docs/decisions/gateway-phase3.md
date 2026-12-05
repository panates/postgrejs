# Gateway phase 3: sessions and tokens

Decided on 2026-12-04. This page fills in the parts of the "Authentication" section of
`docs/decisions/gateway.md` that phase 3 needs. Each section first describes the problem, then
says what was chosen and why, and the list at the end records the decisions themselves.

## What phase 3 delivers, and what it does not

Phase 3 gives the proxy sessions. A login through the proxy opens a session, every connection
that presents its token joins it, and revoking the session closes all of them at once. It also
lets a reloaded page or a dropped network reconnect to the same session.

Reconnecting still logs in again. Before PostgreSQL 18 the proxy cannot open a backend as the
user without the user's password, and the PostgreSQL 18 `oauth` validator that removes this is
phase 5. Until then a reconnect presents the token and also runs SCRAM again, with the password
the tab keeps in memory. The token binds the new connection to the session. It does not replace
the login.

## How the proxy learns the login outcome

The proxy reads the startup phase. A client's first message on a new WebSocket is either a
`StartupMessage`, which carries `user` and `database`, or a `CancelRequest`. A `CancelRequest`
passes through untouched and needs no token: its secret key is its authorization. After a
`StartupMessage` the proxy splits the server's bytes into messages and watches for the first
`ReadyForQuery` or an `ErrorResponse`. Splitting is cheap, because each message starts with a
1-byte type and a 4-byte length.

`AuthenticationOk` does not settle the login. PostgreSQL sends it once the password checks out,
and only then checks that the database exists, that the role may log in (`NOLOGIN`,
`VALID UNTIL`) and the connection limits. Any of these can still end the login with an
`ErrorResponse`. The first implementation showed it: a login to a missing database got
`AuthenticationOk` and then failed. So the session is open only at the first `ReadyForQuery`.

The proxy keeps splitting messages for the whole session, not only the startup, because it
writes messages of its own into the stream (below) and can do that only between two of the
server's messages. It parses only the 5-byte header of each message.

## Delivering the token: a ParameterStatus message

The WebSocket carries the PostgreSQL protocol and nothing else, so the token has to reach the
client inside that protocol or beside it. Recommended: inside it, as a `ParameterStatus` message
named `postgrejs.gateway_token`, which the proxy inserts right before the first `ReadyForQuery`,
among the `ParameterStatus` messages the server sends there itself. A login that fails after
authentication never gets a token.

- The protocol allows the server to send `ParameterStatus` at any time, and clients keep the
  names they do not know. postgrejs stores every one in `sessionParameters`
  (`PgSocket._handleParameterStatus`), except this one, which goes to its token store. A client
  that does not care about the token ignores it.
- Renewal works the same way. Before the token expires, the proxy inserts a fresh one between
  two of the server's messages, and the connection never has to stop for it.
- The alternatives are worse. A WebSocket text frame is treated as a broken relay by every
  client that exists today, so it would need a client change before anything works. A separate
  HTTP endpoint would need credentials of its own to hand out the token, which is the very thing
  the token is meant to be.

## Presenting the token: the WebSocket subprotocol

A browser's `WebSocket` cannot set an `Authorization` header. It can only set the URL, the
subprotocol list and, by itself, cookies.

Recommended: the subprotocol list. The client asks for `postgrejs.v1` plus
`postgrejs.token.<jwt>`, and the proxy answers by choosing `postgrejs.v1`. Kubernetes uses the
same trick for bearer tokens. The token stays out of URLs, so it stays out of access logs and
browser history. A cookie would need the proxy and the page on the same site, `SameSite` set
correctly, and the `Origin` check as the only defence against cross-site use. A query parameter
ends up in logs.

On a handshake that carries a token, the proxy checks the signature and expiry, then the `sid`
against the session store. When the `StartupMessage` arrives, it checks that `user` equals the
token's `sub` and `database` equals its `aud`. A mismatch closes the connection before PostgreSQL
sees it.

## Where the browser keeps the token

Recommended: in memory by default, with an option for the application to keep it elsewhere.

- In memory, a reloaded page has no token, so it logs in again and starts a new session. That
  is the same as today, and nothing in storage can be read by an XSS.
- An application that wants a reload to keep its session passes a store (`get`/`set`) to the
  client and keeps the token in `sessionStorage`, for example. Then a script injected into the
  page can read the token. That choice belongs to the application, not to the driver.

## Lifetime

Recommended: the token lives 10 minutes and is renewed in-band after about 6. Separately, a
session ends 30 minutes after its last connection closes, and 12 hours after it was opened. A
laptop that slept past the token's lifetime logs in again on wake. Both durations are proxy
settings, with these as defaults.

## Logging out

A client that closes its WebSocket with close code `4001` ends the whole session, not only that
connection. Browsers let an application send codes from 3000 to 4999. The postgrejs client
would expose this as something like `connection.close({ logout: true })`.

## The state store

A small PostgreSQL database that belongs to the proxies, as `gateway.md` already decided. The
proposed schema:

```sql
create schema gateway;

-- One row per login. Deleting a row revokes the session; the trigger tells every proxy.
create table gateway.sessions (
  sid         uuid primary key,
  role        text not null,          -- the token's sub
  database    text not null,          -- the token's aud
  opened_at   timestamptz not null default now(),
  expires_at  timestamptz not null,   -- the absolute lifetime
  last_seen   timestamptz not null default now()
);

-- Each proxy's current public key. Private keys never leave the proxy's memory.
create table gateway.keys (
  kid         text primary key,
  proxy       text not null,
  public_key  bytea not null,         -- Ed25519, 32 bytes
  created_at  timestamptz not null default now(),
  retire_at   timestamptz not null    -- kept until no token signed with it can be valid
);

create function gateway.notify_revoke() returns trigger language plpgsql as $$
begin
  perform pg_notify('gateway_revoke', old.sid::text);
  return old;
end $$;

create trigger revoke after delete on gateway.sessions
  for each row execute function gateway.notify_revoke();
```

- Revoking is plain SQL: `delete from gateway.sessions where role = 'alice'`. The trigger
  notifies every proxy, so phase 3 needs no admin API.
- A proxy generates its key pair at startup and inserts the public half. A restart means a new
  `kid`. The old row stays until `retire_at`, so tokens the old key signed still verify on every
  proxy until they expire.
- The proxy migrates the schema itself at startup, with a version row, so installing it means
  passing a connection string.

**Sharing a server.** In a small installation the state database may sit on the same PostgreSQL
server as the customer's, but as a database of its own, never as a schema inside the customer's
database. That keeps classic mode free of any footprint in the customer's database, which is
what `gateway.md` asked for.

**Without a state database.** With no `--state-url` given, the proxy keeps sessions and its key
in memory and warns that it is running as a single instance. Tests and development need nothing
more. A second proxy would not see the first one's sessions, so this mode is for one instance
only.

## Closing live connections

Each proxy keeps a map from `sid` to its open connections. When a `NOTIFY` arrives for a `sid`,
or the client logs out with close code `4001`, the proxy closes those WebSockets with close code
`4003` and shuts down their backends. The client reports the close as an end of session, not as
a network error, so it does not try to reconnect.

## Revocations made outside the proxy

`NOLOGIN`, an expired `VALID UNTIL` and `DROP ROLE` are found by polling `pg_roles` about once a
minute. That needs a connection to the customer's database, through `--monitor-url`, as any role:
`pg_roles` is readable by everyone. Without it, the proxy does not poll, and a role locked in
PostgreSQL keeps its open sessions until they end on their own or are deleted from the state
store.

A changed password cannot be seen this way. Reading `pg_authid` takes a superuser, and asking
for one is out of the question. An application that changes a password and wants the old
sessions gone deletes them from the store.

## The token

A JWT signed with Ed25519, as `gateway.md` decided: `sid`, `sub` (role), `aud` (database), `kid`
in the header, `iat`, `exp`, and `ver: 1`. Nothing else goes in: the token is readable by anyone
holding it.

## Order of work

1. Message framing in the relay, and the startup phase read (`user`, `database`, the outcome).
   Cancel requests pass through untouched.
2. Tokens and sessions in memory: issuing by `ParameterStatus`, presenting by subprotocol,
   checking, renewing, logging out, closing on revocation. A single proxy only.
3. The state database: the schema and its migration, keys in the store, `LISTEN` for revocations,
   a session cache in each proxy.
4. Role polling through `--monitor-url`.
5. The postgrejs client: reading the token, sending it on new connections of the same `Pool` or
   reconnect, the token store option, the reconnect event (`gateway.md`, "The client contract")
   and logout.

Steps 1 to 4 are Rust with tests against a fake PostgreSQL and the local one. Step 5 is the only
change to the driver, and the browser tests run through the proxy as they do now.

## Decided

1. The token reaches the client as a `ParameterStatus` message, not through a protocol of our own
   beside PostgreSQL's.
2. It comes back in the WebSocket subprotocol list, not in a cookie. The browser keeps it in
   memory by default, and an application can supply a store of its own.
3. The state store is a database of its own. In a small installation it may share a server with
   the customer's database. Without `--state-url` the proxy keeps everything in memory, for one
   instance only.
4. Roles are polled through an optional `--monitor-url`.
5. Lifetimes start at the defaults above: the token 10 minutes, renewed at about 6; the session
   30 minutes idle and 12 hours in all. All four are settings, so they can change without a
   protocol change.
