import type { Connection } from '../connection/connection.js';
import type { ConnectionLostError } from '../protocol/connection-lost-error.js';
import type { DatabaseError } from '../protocol/database-error.js';
import type { DebugEvent } from './connection-events.js';
import type { ReconnectEvent } from './gateway.js';
import type { QueryOptions } from './query-options.js';
import type { ScriptExecuteOptions } from './script-execute-options.js';

/** What the pool's `error` event carries when it could not open a connection. */
export interface PoolErrorInfo {
  /** When the request that needed the connection was made (`Date.now()`). */
  requestTime: number;
  /** How many attempts have been made so far. */
  tries: number;
  /** The `acquireMaxRetries` the pool was configured with. */
  maxRetries: number;
}

/**
 * The events a `Pool` emits, with the arguments each listener receives.
 *
 * `notice`, `debug`, `execute` and `query` are wired to a connection
 * when it is acquired, and only if the pool has a listener for them then:
 * a listener added later sees only connections acquired after it.
 */
export interface PoolEvents {
  /**
   * A connection left the pool. `resource` is the pool's internal
   * connection object, not the `Connection` that `acquire()` returns.
   */
  acquire: [resource: any];
  /** A connection went back into the pool. */
  release: [resource: any];
  /**
   * The pool removed a connection: an idle timeout, `close()`, a failed
   * validation, or a connection that died. `reason` is set only when the
   * socket closed without being asked to.
   */
  destroy: [resource: any, reason?: ConnectionLostError];
  /**
   * With `info`: the pool could not open a connection. Without it: a
   * pooled connection died (a `ConnectionLostError`, code `'08006'`, also
   * the `reason` of its `destroy`), or a connection could not be released
   * in the background.
   */
  error: [err: Error, info?: PoolErrorInfo];
  /**
   * A pooled connection received a notice. `connection` is included
   * because a `pool.query()` caller never holds one.
   */
  notice: [msg: DatabaseError, connection: Connection];
  /** Forwarded from the connection's `execute` event. */
  execute: [sql: string, options?: ScriptExecuteOptions];
  /** Forwarded from the connection's `query` event. */
  query: [sql: string, options?: QueryOptions];
  /**
   * The connection `listen()` uses opened again after a loss and
   * subscribed to every channel again.
   *
   * Added in 3.18.0.
   */
  reconnect: [event: ReconnectEvent];
  /** Internal tracing, from the pool and its connections. */
  debug: [event: DebugEvent];
}
