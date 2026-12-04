import type { PoolConfiguration as LPoolConfiguration } from 'lightning-pool';
import type { ConnectionOptions as TlsConnectionOptions } from 'tls';
import type { SmartBufferConfig } from '../protocol/smart-buffer.js';
import type { DebugLogger } from '../types.js';
import type { DataMappingOptions } from './data-mapping-options.js';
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
   * A whole connection string, as an alternative to the fields below -
   * `pg`'s spelling of what this client also accepts as a bare string
   * (`new Connection('postgres://...')`).
   *
   * Like `pg`, what the string names wins over a field of the same name
   * beside it, so a value the string carries is not quietly overridden
   * by one that was left in the object. Fields the string does not name
   * are kept.
   */
  connectionString?: string;
  /**
   * Host name, IP, the directory of a unix socket (a value starting with
   * `/`), or the `ws://` or `wss://` address of a WebSocket relay.
   *
   * A relay address opens a WebSocket instead of a TCP socket and sends
   * the PostgreSQL protocol over it unchanged, one binary frame per
   * write; the relay decides which server the bytes go to, so `port` is
   * not used. This is how a browser connects, since a browser cannot open
   * a TCP socket, and it works the same on any runtime with a global
   * `WebSocket`.
   *
   * Over a relay, encryption is the WebSocket's: use `wss://`. TLS between
   * this client and PostgreSQL is not negotiated through it, so `ssl`,
   * `requireSSL` and `sslNegotiation: 'direct'` are refused with a relay
   * address, and SCRAM runs without channel binding.
   *
   * Relay addresses were added in 3.17.0.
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
   * Additional servers to try, in order, when the first one cannot be used.
   *
   * Also accepted as a comma-separated `host`, or in a connection string:
   * `postgres://a:5432,b:5433/db`. Each entry falls back to the top-level
   * `port` when it does not carry one of its own.
   *
   * Selection happens when a connection is opened, so a cluster that has
   * failed over to another node is found on the next connect - a query
   * already in flight when a server goes down still fails.
   */
  hosts?: { host: string; port?: number }[];
  /**
   * Which server in `hosts` is acceptable, mirroring libpq's option of the
   * same name: `read-write`, `read-only`, `primary`, `standby` or
   * `prefer-standby`. A server that does not match is dropped and the next
   * one tried, which is how `read-write` finds the current primary.
   */
  targetSessionAttrs?: TargetSessionAttrs;
  /**
   * How TLS is started: `postgres` asks first with an
   * SSLRequest and waits for the server's yes or no; `direct` begins the
   * TLS handshake straight away, announcing the `postgresql` protocol over
   * ALPN so the server can tell what it is talking to.
   *
   * Direct saves a round trip and leaves no plaintext preamble for a
   * middlebox to read or strip, but it needs PostgreSQL 17 or later and
   * `ssl` set - an older server just closes the connection.
   *
   * @defaultValue `'postgres'`
   */
  sslNegotiation?: 'postgres' | 'direct';
  /**
   * Whether SCRAM authentication binds itself to the TLS channel, mirroring
   * libpq's option of the same name: `prefer` (the default, as in libpq)
   * uses it when the server offers it, `require` refuses to connect
   * otherwise, `disable` never asks for it.
   *
   * Binding mixes a hash of the server's certificate into the SCRAM proof,
   * so an attacker who terminates TLS in the middle - necessarily with a
   * different certificate - cannot relay the exchange. It is what protects
   * the login when the certificate itself is not verified, which is the
   * usual case with `sslmode=require` or a self-signed certificate.
   *
   * @defaultValue `'prefer'`
   */
  channelBinding?: 'prefer' | 'require' | 'disable';
  /**
   * Requests protocol 3.2 (PostgreSQL 18+) instead of 3.0, so a
   * `cancel()` in progress on this connection can't be forged by an
   * attacker guessing a 4-byte secret key - 3.2 lets the server hand out
   * one up to 256 bytes instead. An older server simply
   * reports back that it doesn't support 3.2 (see
   * `Connection.protocolNegotiation`) and the session proceeds at 3.0
   * exactly as if this had never been set, so turning it on is never a
   * connection-breaking choice - just not something every server rewards
   * yet.
   *
   * @defaultValue false
   */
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
   * How long to wait for the socket to connect, in milliseconds. Read
   * from `PGCONNECT_TIMEOUT` when not given.
   *
   * @defaultValue 30000
   */
  connectTimeoutMs?: number;
  /**
   * Whether a statement run outside a transaction commits on its own.
   *
   * On, which is also what leaving it unset does, each statement outside
   * an explicit transaction commits by itself, as PostgreSQL does.
   * `false` makes the first statement outside a transaction send `BEGIN`
   * before it, so a transaction opens implicitly and stays open until
   * `commit()` or `rollback()`, or until a later call passes
   * `autoCommit: true`. A call overrides this with
   * `QueryOptions.autoCommit`.
   *
   * @defaultValue true
   */
  autoCommit?: boolean;
  /**
   * Reuse a server-side prepared statement for SQL this connection has run
   * before, instead of parsing it again every time.
   *
   * On by default. A repeated query then costs Bind/Execute rather than
   * Parse/Bind/Describe/Execute, which on fifty concurrent calls of one
   * statement measured 0.97ms against 3.13ms.
   *
   * Turn it off when named prepared statements cannot survive between
   * calls - the usual case being PgBouncer in transaction pooling mode
   * before 1.21, which hands each transaction a different backend, so a
   * statement prepared on one is missing on the next.
   *
   * Nothing is prepared the first time SQL is seen: only its second use
   * gets a name and a cache entry, so a query that runs once costs what
   * it would cost with this off. A call overrides this with
   * `QueryOptions.prepare`.
   *
   * @defaultValue true
   */
  prepare?: boolean;
  /**
   * How many prepared statements one connection keeps. The least recently
   * used is closed when the limit is reached, so an application that
   * builds SQL text dynamically cannot accumulate statements on the server
   * without bound.
   *
   * @defaultValue 64
   */
  preparedStatementCacheSize?: number;
  /**
   * Whether a statement that fails inside a transaction leaves the
   * transaction usable.
   *
   * When on, each statement run inside a transaction is wrapped in a
   * savepoint. If it fails, the connection rolls back to that savepoint
   * and the error is still thrown, but the transaction carries on as if
   * the statement had never run. When off, a failed statement aborts the
   * whole transaction, as it does in PostgreSQL itself, and every later
   * statement fails until it is rolled back. Outside a transaction this
   * has no effect. A call overrides it with `QueryOptions.rollbackOnError`.
   *
   * @defaultValue true
   */
  rollbackOnError?: boolean;
  /**
   * Whether a thrown error's stack trace points at the application code
   * that called query()/execute() (etc.) across the `await`, instead of an
   * internal async frame inside this library.
   *
   * Getting this right costs a real, measurable amount of CPU when many
   * calls are in flight at once (e.g. a burst of pipelined queries on one
   * connection) - set to `false` to skip it, which is also what makes an
   * apples-to-apples benchmark against a client that does not offer this
   * fair.
   * @defaultValue true
   */
  asyncErrorHandling?: boolean;
  /**
   * Whether `query()`/`execute()` (etc.) measure how long the call took -
   * `CommandResult.executeTime` and `ScriptResult.totalTime`.
   *
   * Off by default: each measurement is a `performance.now()` call, and
   * unlike `asyncErrorHandling` there is no way to compute it lazily only
   * once something actually reads it - a real, if small, cost paid on
   * every call whether or not the result is ever inspected, and one a
   * client that does not offer this at all does not pay. Set to `true` to
   * turn it on, connection-wide or for one call.
   * @defaultValue false
   */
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
   * Configures the buffer outgoing messages are built in before they are
   * written to the socket: how it grows (`pageSize`), its ceiling
   * (`maxLength`) and when grown capacity is released (`houseKeepMs`).
   * `PGMAX_BUFFER_SIZE` sets `maxLength` when not given.
   */
  buffer?: SmartBufferConfig;
  /**
   * Whether statements may share a connection with statements already in
   * flight - the default for every call here, which
   * `QueryOptions.pipeline` overrides per statement and describes in
   * full.
   *
   * Defaults to **on for a `Connection`** (what one has always done) and
   * **off for a `Pool`**, where sharing also means running on a
   * connection other callers are using. `true` on a pool turns it on for
   * every query that can take it; `false` on a connection gives the
   * behaviour of a client that waits for each reply before sending the
   * next statement.
   */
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
   * How many of Pool.query()'s one-shot queries may share a single pooled
   * connection at the same time. Values below 1 are taken as 1.
   *
   * PostgreSQL correlates responses to requests by order, so several
   * queries can be in flight on one connection at once, each with its own
   * Sync and therefore its own error boundary. Dispatching that way means
   * `max` stops being a ceiling on concurrent queries and becomes only a
   * ceiling on connections - with the default pool of 10, a burst of 1000
   * queries no longer has to run as 100 sequential rounds of 10.
   *
   * Only queries that asked to be pipelined are counted, since sharing a
   * pooled connection is opt-in - see `pipeline`. Setting this to 1 is
   * the other way to turn it off. Connections handed out by acquire()
   * are never shared whatever either is set to, so transactions, cursors
   * and prepared statements are unaffected.
   *
   * @defaultValue 100
   */
  pipelineMaxQueries?: number;

  /**
   * How many pooled connections the pipelined path may borrow at once.
   * Negative values are taken as 0.
   *
   * The server runs one connection's statements serially, so a burst
   * spread over ten connections finishes in a fraction of the time it
   * takes on one. Borrowed connections are handed straight back the
   * moment they go idle, so this is a ceiling on how wide a single burst
   * may fan out, not a reservation - lower it to keep connections free
   * for acquire() while a burst is running.
   *
   * @defaultValue the pool's own `max`
   */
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
