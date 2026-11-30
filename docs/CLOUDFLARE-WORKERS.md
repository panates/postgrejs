# Cloudflare Workers

PostgreJS runs on Cloudflare Workers with no code of its own for the runtime: `nodejs_compat`
supplies `node:net`, `node:crypto` and the rest, and the client uses them as it does on Node.

Everything below was measured on **workerd via `wrangler dev`**, against PostgreSQL 18, with
postgrejs 3.13.0 installed from npm.

## Setup

```jsonc
// wrangler.jsonc
{
  "name": "my-worker",
  "main": "src/index.ts",
  "compatibility_date": "2026-09-01",
  "compatibility_flags": ["nodejs_compat"]
}
```

```ts
import { Connection } from 'postgrejs';

export default {
  async fetch(): Promise<Response> {
    const db = new Connection({
      host: '…', port: 5432, user: '…', password: '…', database: '…',
    });
    await db.connect();
    try {
      const r = await db.query('select now() as t', { objectRows: true });
      return Response.json(r.rows![0]);
    } finally {
      await db.close();
    }
  },
};
```

The `nodejs_compat` flag is required. Without it the bundle fails on the first `node:` import.

## What works

- Connecting, querying, and every decode path - the wire protocol needs nothing the runtime
  does not have.
- SCRAM and MD5 authentication. SCRAM runs on WebCrypto, which the runtime has natively; MD5
  uses `createHash('md5')` from `nodejs_compat`. Both logged in against PostgreSQL 18 under
  wrangler dev 4.169, once SCRAM had moved off `node:crypto`.
- Prepared statements, cursors, `COPY`, large objects - none of them touch the runtime
  differently from a query.

## TLS

A connection asking for TLS opens a socket of the runtime's own and upgrades it with
`startTls()`, because `tls.connect({ socket })` is not something workerd can carry out. The
exchange either side of the upgrade is the same one as everywhere else: `SSLRequest`, the server's
`S`, then the handshake.

Two limits come with it, and neither is this client's to lift.

**The certificate has to chain to a public CA.** Workerd's entire TLS surface is

```ts
type TlsOptions = { expectedServerHostname?: string }
```

so nothing on this runtime can say which certificate to trust - not this client, and not `pg` or
postgres.js, which drop `ca`, `cert` and `rejectUnauthorized` on the floor for the same reason.
A `ca` of your own, a client certificate, and `rejectUnauthorized: false` are all accepted by the
API here and ignored there. In particular **a local PostgreSQL with a self-signed certificate
cannot be reached over TLS at all**, which is most development setups.

**`sslNegotiation: 'direct'` is refused by name.** TLS from the first byte needs the `postgresql`
ALPN protocol announced in the handshake, and the runtime's socket options are
`{ secureTransport, allowHalfOpen }` - there is nowhere to say it. Left to try, the server answers
by closing and workerd reports an internal error with a reference number, so the client raises
this instead:

> sslNegotiation "direct" is not available on Cloudflare Workers: it needs the "postgresql" ALPN
> protocol, which the runtime offers no way to announce. Leave sslNegotiation unset to negotiate
> with SSLRequest instead.

**Channel binding cannot be used, and `channelBinding: 'require'` is refused.** Binding mixes a
hash of the server's certificate into the SCRAM proof, and there is no certificate to hash here.
The default `prefer` notices and authenticates without it; `require` says so by name rather than
claiming the connection is not encrypted, which it may well be.

### What has been checked

Measured against a managed PostgreSQL 18 with a Let's Encrypt certificate, from `wrangler dev`:

```
ok     socket=WorkerdSocket secure=true  rows={"n":1}   1022ms
```

and, on the same server with `sslmode` removed:

```
FAIL   28000 connection is insecure (try using `sslmode=require`)
```

The second is what makes the first mean something: that server refuses unencrypted connections, so
a query that answered could only have answered over TLS.

`pg_stat_ssl` is not a useful check through a provider like this one and was tried first: it reads
`ssl=false` even on Node over a real `TLSSocket`, because the TLS is terminated in front of
PostgreSQL and the backend sees a plain connection.

### Reaching a database that requires TLS

Use [Hyperdrive](https://developers.cloudflare.com/hyperdrive/). It connects to the database from
Cloudflare's own network and terminates TLS there, then hands the Worker a plain connection to
speak to - which is the half this client already does. Connection pooling comes with it, which a
Worker cannot do for itself; see below.

Bind it and pass its connection string straight to the client:

```jsonc
// wrangler.jsonc
"hyperdrive": [{ "binding": "HYPERDRIVE", "id": "<your-config-id>" }]
```

```ts
interface Env {
  HYPERDRIVE: { connectionString: string };
}

export default {
  async fetch(_req: Request, env: Env): Promise<Response> {
    const db = new Connection(env.HYPERDRIVE.connectionString);
    await db.connect();
    try {
      const r = await db.query('select current_database() as db', { objectRows: true });
      return Response.json(r.rows![0]);
    } finally {
      await db.close();
    }
  },
};
```

The string it hands over carries `sslmode=disable`, and that is the point rather than a weakening:
the TLS that protects the database is the leg Hyperdrive holds, and the Worker's leg does not
leave Cloudflare.

`wrangler dev` serves the binding locally without an account - point it at any database with

```sh
export WRANGLER_HYPERDRIVE_LOCAL_CONNECTION_STRING_HYPERDRIVE="postgres://user:pass@127.0.0.1:5432/db"
```

That is how the example above was checked here, end to end, against PostgreSQL 18. What it does
not exercise is the deployed path - a Worker on Cloudflare reaching a real Hyperdrive config -
since the local binding proxies straight to the string you give it. That leg is Hyperdrive's own
protocol handling and is not specific to this client, but it is not something this document has
measured.

## Other differences worth knowing

**Unix domain sockets** are not reachable: there is no filesystem to put one on.

**A `Pool` does not outlive a request** in the way it does on a server. A Worker isolate may be
reused between requests and may not, so a pool created at module scope is a cache that may be
cold at any time rather than a pool with a known size. Hyperdrive is where connection reuse
actually lives on this platform. If a pool is kept at module scope anyway, give it `maxUses: 1`: a
connection is then closed when it is released instead of going back to the idle list, so one opened
while serving a request is never handed to the next. Workers refuse I/O on an object another
request created, which is the failure this avoids.

**`LISTEN`/`NOTIFY` and logical replication** need a connection that stays open and a process that
stays alive to hear it. Neither is a thing a request-scoped Worker has.

**`os.totalmem()` answers 0** on workerd rather than throwing, so the buffer ceiling this client
derives from it falls back to its own 2 GB cap. Nothing to configure; noted because the number
differs from what the same code reports on Node.
