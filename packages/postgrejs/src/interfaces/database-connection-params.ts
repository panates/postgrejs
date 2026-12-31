import type { PoolConfiguration as LPoolConfiguration } from 'lightning-pool';
import type { ConnectionOptions as TlsConnectionOptions } from 'tls';
import type { SmartBufferConfig } from '../protocol/smart-buffer.js';
import type { DebugLogger } from '../types.js';
import type { DataMappingOptions } from './data-mapping-options.js';
import type { GatewayTokenStore, ReconnectHook } from './gateway.js';
import type { QueryOptions } from './query-options.js';

/**
 * Where the server is and how to log in.
 *
 * Every field is optional: what is left out is taken from the
 * environment - `PGHOST`, `PGPORT`, `PGUSER`, `PGPASSWORD`, `PGDATABASE`
 * and the rest, the same variables `psql` reads - and what neither
 * gives falls back to PostgreSQL's own defaults.
 */
export interface DatabaseConnectionParams {
  /**
   * A whole connection string (`postgres://...`), as an alternative to the
   * fields below. What the string names wins over the same field set
   * beside it; other fields are kept.
   */
  connectionString?: string;
  /**
   * Host name, IP address, unix socket directory (starting with `/`), or
   * the `ws://`/`wss://` address of a WebSocket relay. A relay is how a
   * browser connects; use `wss://`, because `ssl` and `requireSSL` are
   * refused with a relay. Relay addresses were added in 3.17.0.
   *
   * @example
   * ```ts
   * const connection = new Connection({
   *   host: 'wss://relay.example.com/postgres',
   *   user: 'app',
   *   password: '...',
   * });
   * ```
   */
  /* Over a relay the PostgreSQL protocol goes over the WebSocket unchanged,
     one binary frame per write, and the relay decides which server the
     bytes go to, so `port` is not used. TLS to PostgreSQL is not negotiated
     through it, so `sslNegotiation: 'direct'` is refused as well and SCRAM
     runs without channel binding. It works on any runtime with a global
     WebSocket. */
  host?: string;
  /** Port the server listens on. Not used for a WebSocket relay address. */
  port?: number;
  /** Role to connect as. */
  user?: string;
  /**
   * The password, or a function asked for one when the server wants it -
   * which is where a rotating credential or a secret store goes.
   */
  password?: string | (() => string | Promise<string>);
  /**
   * An access token to log in with through postgrejs-gateway, in place of
   * a password: a token the gateway made with its `access-token` command,
   * or one from an identity provider the gateway trusts. Or
   * a function that returns one, asked at every login that does not join a
   * gateway session already, which is where an application refreshes a
   * provider's token.
   *
   * The gateway finds the role in the token, so `user` may be left out; a
   * `user` that names another role is refused. Only a `ws://` or `wss://`
   * host takes it, and `connect()` throws with any other: PostgreSQL would
   * keep the token as a setting that `SHOW` reads.
   *
   * Added in 3.18.0.
   *
   * @example
   * ```ts
   * const connection = new Connection({
   *   host: 'wss://gateway.example.com',
   *   database: 'shop',
   *   accessToken: () => auth.getAccessToken(),
   * });
   * ```
   */
  accessToken?: string | (() => string | Promise<string>);
  /** Database to connect to. */
  database?: string;
  /** What this connection calls itself, shown in `pg_stat_activity`. */
  applicationName?: string;
  /**
   * Opens the connection in replication mode, which is what lets it run
   * START_REPLICATION. Set by LogicalReplication; a connection in this mode
   * cannot serve ordinary queries once streaming has begun.
   */
  replication?: 'database' | 'true';
  /**
   * More servers to try, in order, when the first cannot be used. Also
   * accepted as a comma-separated `host` or in a connection string
   * (`postgres://a:5432,b:5433/db`). An entry without a port uses `port`.
   */
  /* Selection happens when a connection is opened, so a failover is found
     on the next connect; a query in flight when a server goes down still
     fails. */
  hosts?: { host: string; port?: number }[];
  /**
   * Which server in `hosts` is acceptable, as in libpq. A server that does
   * not match is skipped; `read-write` finds the current primary.
   */
  targetSessionAttrs?: TargetSessionAttrs;
  /**
   * How TLS starts. `postgres` asks the server first; `direct` starts the
   * TLS handshake at once, saving a round trip. `direct` needs PostgreSQL
   * 17+ and `ssl`.
   *
   * @defaultValue `'postgres'`
   */
  /* direct announces the postgresql protocol over ALPN and leaves no
     plaintext preamble for a middlebox to read or strip; an older server
     just closes the connection. */
  sslNegotiation?: 'postgres' | 'direct';
  /**
   * Whether SCRAM login is bound to the TLS channel, as in libpq: `prefer`
   * uses it when the server offers it, `require` refuses to connect
   * without it, `disable` never uses it. It protects the login against a
   * man in the middle when the certificate is not verified.
   *
   * @defaultValue `'prefer'`
   */
  /* Binding mixes a hash of the server's certificate into the SCRAM proof,
     so whoever terminates TLS in the middle - necessarily with a different
     certificate - cannot relay the exchange. That is the usual case with
     sslmode=require or a self-signed certificate. */
  channelBinding?: 'prefer' | 'require' | 'disable';
  /**
   * Ask for protocol 3.2 (PostgreSQL 18+), whose longer cancel key is
   * harder to forge. An older server falls back to 3.0, so it is safe to
   * turn on.
   *
   * @defaultValue false
   */
  /* 3.0's secret key is 4 bytes; 3.2 allows up to 256. The fallback is
     reported in Connection.protocolNegotiation and the session proceeds
     at 3.0 as if this had never been set. */
  longCancelKey?: boolean;
  /**
   * Refuse to connect unless the connection can be encrypted. Without
   * it, a server that answers the SSL request with "no" is talked to in
   * plaintext.
   *
   * A connection string's `sslmode` of `require`, `verify-ca` or
   * `verify-full` sets it. Refused with a WebSocket relay address (see
   * `host`).
   *
   * @defaultValue false
   */
  requireSSL?: boolean;
  /**
   * Node.js TLS options (`tls.ConnectionOptions`) used when the connection
   * is encrypted - certificates, `rejectUnauthorized` and so on. Setting
   * it asks the server for TLS. Refused with a WebSocket relay address
   * (see `host`).
   */
  ssl?: TlsConnectionOptions;
  /**
   * Session time zone, sent as `SET timezone TO ...` right after
   * connecting. Read from `PGTZ` when not given; left unset, the server's
   * own setting applies.
   */
  timezone?: string;
  /**
   * Default schema, sent as `SET search_path = ...` right after
   * connecting. Read from `PGSCHEMA` when not given; left unset, the
   * server's own `search_path` applies.
   */
  schema?: string;
  /**
   * How long to wait for a server to be ready, in milliseconds: the socket
   * to connect, TLS and the login. With several hosts it applies to each.
   * Time spent in a `password` or `accessToken` function does not count.
   * Read from `PGCONNECT_TIMEOUT` when not given.
   *
   * @defaultValue 30000
   */
  connectTimeoutMs?: number;
  /**
   * Whether each statement outside a transaction commits on its own.
   * `false` opens a transaction before the first statement, and it stays
   * open until `commit()` or `rollback()`. `QueryOptions.autoCommit`
   * overrides it per call.
   *
   * @defaultValue true
   */
  autoCommit?: boolean;
  /**
   * Cache SQL that runs more than once as a prepared statement, so it is
   * not parsed again. Turn it off behind PgBouncer in transaction mode
   * before 1.21. `QueryOptions.prepare` overrides it per call.
   *
   * @defaultValue true
   */
  /* A repeated query then costs Bind/Execute instead of
     Parse/Bind/Describe/Execute: fifty concurrent calls of one statement
     measured 0.97ms against 3.13ms. Older PgBouncer in transaction mode
     hands each transaction a different backend, so a statement prepared on
     one is missing on the next. Nothing is prepared on first sight: only
     the second use gets a name and a cache entry, so a query that runs once
     costs what it would with this off. */
  prepare?: boolean;
  /**
   * How many prepared statements one connection keeps. The least recently
   * used one is closed when the limit is reached.
   *
   * @defaultValue 64
   */
  preparedStatementCacheSize?: number;
  /**
   * Whether a failed statement inside a transaction leaves the transaction
   * usable. When on, the statement is rolled back alone and the error is
   * still thrown; when off, the whole transaction is aborted, as in
   * PostgreSQL. `QueryOptions.rollbackOnError` overrides it per call.
   *
   * @defaultValue true
   */
  /* Implemented with a savepoint around each statement run inside a
     transaction. Outside a transaction it has no effect. */
  rollbackOnError?: boolean;
  /**
   * Make error stack traces point at the code that called `query()` or
   * `execute()`, not at the driver's internals. Turn it off to save CPU
   * when many calls run at once.
   *
   * @defaultValue true
   */
  /* The cost is measurable under a burst of pipelined queries on one
     connection, and turning it off is what makes a benchmark against a
     client without this feature fair. */
  asyncErrorHandling?: boolean;
  /**
   * Measure how long each call takes, in `CommandResult.executeTime` and
   * `ScriptResult.totalTime`. Can also be turned on for one call.
   *
   * @defaultValue false
   */
  /* Off by default because each measurement is a performance.now() call
     paid on every call, and unlike asyncErrorHandling it cannot be computed
     lazily when something reads it. */
  timing?: boolean;
  /**
   * A callback for internal debug logging, called with a namespace and
   * `util.format`-style arguments.
   *
   * Nothing in the driver calls it.
   *
   * @deprecated Ignored, and removed in the next major version. Listen to
   * the `debug` event on `Connection` or `Pool` instead.
   */
  debugLogger?: DebugLogger;
}

/**
 * Which server in a list is acceptable, checked after connecting - the
 * same values `libpq` takes, and how a client finds the primary.
 */
export type TargetSessionAttrs =
  'read-write' | 'read-only' | 'primary' | 'standby' | 'prefer-standby';

/** Options passed down to the socket itself. */
export interface SocketOptions {
  /**
   * Whether TCP keep-alive is turned on. Only an explicit `false` turns
   * it off.
   *
   * @defaultValue true
   */
  keepAlive?: boolean;
}

/**
 * The data-mapping options a connection can answer for every statement
 * on it, so a caller that always wants the same shape says so once.
 *
 * Each is the default for `QueryOptions`'s field of the same name and
 * is described there; a value on the call always wins. `fetchAsString`
 * and `unknownTypesAsString` are the two with a cost worth knowing
 * about - see `fetchAsString` in QueryOptions.
 */
export type ConnectionMappingDefaults = DataMappingOptions &
  Pick<QueryOptions, 'objectRows' | 'rowDecoder' | 'typeMap' | 'columnFormat'>;

/**
 * Everything a `Connection` can be given: where the server is, how to
 * talk to it, and the defaults every statement on it inherits.
 */
export interface ConnectionConfiguration
  extends DatabaseConnectionParams, SocketOptions, ConnectionMappingDefaults {
  /**
   * How the buffer outgoing messages are built in grows and shrinks.
   * `PGMAX_BUFFER_SIZE` sets `maxLength` when not given.
   */
  buffer?: SmartBufferConfig;
  /**
   * Where a connection through postgrejs-gateway keeps its session token.
   * See `GatewayTokenStore`.
   *
   * Added in 3.18.0.
   *
   * @defaultValue a store in memory: one per `Connection`, one per `Pool`
   */
  gatewayTokenStore?: GatewayTokenStore;
  /**
   * Called when a `Connection` that was open closes on its own, to decide
   * whether it opens again. Without it the connection stays closed, as it
   * always has.
   *
   * Things to know:
   *
   * - It is not called after `close()`, for a `connect()` that failed, or
   *   when a postgrejs-gateway ended the session (`sessionEnded` on the
   *   `ConnectionLostError`).
   * - A failed try calls it again, with `attempt` one higher.
   * - The new connection is a new PostgreSQL session: temporary tables,
   *   prepared statements, `SET` values and an open transaction are gone,
   *   and the queries that were running have failed. `listen()`
   *   subscriptions are sent again. The connection emits `reconnect` once
   *   it is ready.
   * - Connections a `Pool` hands out do not use it: the pool replaces a
   *   lost one. The pool's `listen()` connection does, and tries again
   *   every 500 ms without it.
   *
   * @example
   * ```ts
   * const connection = new Connection({
   *   host: 'wss://gateway.example.com',
   *   reconnect: ({ attempt, inTransaction }) =>
   *     inTransaction || attempt > 5 ? false : attempt * 1000,
   * });
   * ```
   *
   * Added in 3.18.0.
   */
  reconnect?: ReconnectHook;
  /**
   * The default `QueryOptions.pipeline` for every call: whether statements
   * may be sent while others are still running on the same connection.
   *
   * @defaultValue `true` for a `Connection`, `false` for a `Pool`
   */
  /* On a pool, sharing also means running on a connection other callers
     are using, which is why it is opt-in there. `false` on a connection
     behaves like a client that waits for each reply before sending the
     next statement. */
  pipeline?: boolean;
}

/**
 * A connection's configuration, plus how many of them to keep and how
 * long an idle one lives.
 */
export interface PoolConfiguration
  extends ConnectionConfiguration, LPoolConfiguration {
  /**
   * Whether an idle connection is checked before `acquire()` hands it
   * out: it must be in the ready state and answer `select 1`, or it is
   * closed and the request tries another. Each check is one round trip.
   * Off by default here, unlike lightning-pool's own `validation`.
   *
   * @defaultValue false
   */
  validation?: boolean;

  /**
   * Number of times a connection may be handed out by `acquire()` before
   * the pool retires it: on release it is closed instead of going back
   * to idle. Matches `pg-pool`'s option of the same name.
   *
   * Added in 3.16.0.
   *
   * @defaultValue 0 (unlimited)
   */
  maxUses?: number;

  /**
   * If `true`, idle connections are handed out first-in-first-out (the
   * longest-idle first); if `false`, last-in-first-out (the most recently
   * released first).
   *
   * Passed on to lightning-pool since 3.16.1; earlier versions accepted
   * it and ignored it.
   *
   * @defaultValue true
   */
  fifo?: boolean;

  /**
   * Milliseconds between housekeeping passes, which close connections
   * idle longer than `idleTimeoutMillis` and keep `min`/`minIdle` met.
   *
   * Passed on to lightning-pool since 3.16.1; earlier versions accepted
   * it and ignored it.
   *
   * @defaultValue 1000
   */
  houseKeepInterval?: number;

  /**
   * How many pipelined `Pool.query()` calls may share one pooled
   * connection at once; 1 turns sharing off. Values below 1 count as 1.
   * Connections from `acquire()` are never shared.
   *
   * @defaultValue 100
   */
  /* PostgreSQL correlates responses to requests by order, so several
     queries can be in flight on one connection, each with its own Sync and
     error boundary. `max` then caps connections rather than concurrent
     queries: with the default pool of 10, a burst of 1000 queries no longer
     runs as 100 rounds of 10. Only queries that asked to be pipelined are
     counted, so transactions, cursors and prepared statements are not
     affected. */
  pipelineMaxQueries?: number;

  /**
   * How many pooled connections pipelined queries may use at once.
   * Lower it to keep connections free for `acquire()` during a burst.
   * Negative values count as 0.
   *
   * @defaultValue the pool's own `max`
   */
  /* The server runs one connection's statements serially, so a burst over
     ten connections finishes far sooner than on one. Borrowed connections
     go back the moment they are idle, so this caps how wide a burst fans
     out; it reserves nothing. */
  pipelineMaxConnections?: number;

  /**
   * A name for the pool, which instrumentation reports metrics under
   * (`db.client.connection.pool.name` in OpenTelemetry, as
   * `postgrejs-otel` reports it). Without one, the database name is used,
   * and the pools of one database are counted together.
   *
   * Added in 3.15.0.
   */
  name?: string;
}
