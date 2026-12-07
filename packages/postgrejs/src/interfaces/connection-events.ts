import type { NotificationMessage } from '../connection/connection.js';
import type { ConnectionLostError } from '../protocol/connection-lost-error.js';
import type { DatabaseError } from '../protocol/database-error.js';
import type { ReconnectEvent } from './gateway.js';
import type { QueryOptions } from './query-options.js';
import type { ScriptExecuteOptions } from './script-execute-options.js';

/**
 * What a `debug` event carries. Built only while a `debug` listener is
 * attached.
 */
export interface DebugEvent {
  /** Where it was emitted, such as `'Connection.query'`. */
  location: string;
  /** What happened. */
  message: string;
  /** The SQL involved, when there is one. */
  sql?: string;
  /** Other fields some events add. */
  [key: string]: any;
}

/**
 * The events a `Connection` emits, with the arguments each listener
 * receives.
 *
 * @example
 * ```ts
 * connection.on('notice', msg => console.log(msg.message));
 * ```
 */
export interface ConnectionEvents {
  /** The connection has started opening its socket. */
  connecting: [];
  /**
   * Start-up is done, including the `search_path` and `timezone`
   * statements the configuration asks for. Fires once per `connect()`.
   */
  ready: [];
  /**
   * The socket has closed. `reason` is set only when it closed on its own
   * (the backend was terminated, a failover, a network fault), never after
   * `close()`. A running query rejects with the same object.
   */
  close: [reason?: ConnectionLostError];
  /**
   * `close(terminateWait)` forced the socket closed because running
   * queries did not finish in time.
   */
  terminate: [];
  /**
   * The connection opened again after a loss, because the `reconnect` hook
   * asked for it. It is a new PostgreSQL session, with its `listen()`
   * subscriptions sent again.
   *
   * Added in 3.18.0.
   */
  reconnect: [event: ReconnectEvent];
  /** A pooled connection went back to its `Pool` on `close()`. */
  release: [];
  /**
   * The socket of a connection that was up closed on its own; `err.code`
   * is `'08006'`. Fires before `close`, with the same object. Safe to
   * leave unhandled. A failed `connect()` rejects instead.
   */
  error: [err: ConnectionLostError];
  /**
   * The server sent a notice (`RAISE NOTICE`, "does not exist, skipping").
   * It never affects the running call.
   */
  notice: [msg: DatabaseError];
  /** A `NOTIFY` arrived on a channel this connection listens to. */
  notification: [msg: NotificationMessage];
  /**
   * Right before `execute()`, `copyTo()` or `copyFrom()` sends its SQL.
   * The copy methods pass no options.
   */
  execute: [sql: string, options?: ScriptExecuteOptions];
  /** Right before `query()` sends its SQL. */
  query: [sql: string, options?: QueryOptions];
  /** Internal tracing, built only while a listener is attached. */
  debug: [event: DebugEvent];
}
