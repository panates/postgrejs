/**
 * The error for a connection whose socket closed without anyone asking
 * it to: the backend was terminated by an administrator, a failover, a
 * network fault.
 *
 * Its message is always `Connection terminated unexpectedly`. Use it to
 * tell a lost connection apart from other errors, for example in a
 * `Pool` `'error'` listener, which also fires when a new connection could
 * not be opened.
 *
 * Things to know:
 *
 * - The same object is the reason on `Connection`'s `'close'` event, the
 *   second argument of `Pool`'s `'destroy'` event, the argument of
 *   `Pool`'s `'error'` event, and the rejection of the query in flight.
 *   Compare by identity to pair them.
 * - `code` is always `08006` (SQLSTATE `connection_failure`), so you can
 *   branch without `instanceof`. The server never sends this code itself.
 * - `processID` names the backend. `cause` holds the socket error, when
 *   there was one.
 * - A `close()` you called yourself never produces one: a query still in
 *   flight is rejected with a plain `Error('Connection closed')`. So
 *   `code === '08006'` reliably means something went wrong.
 * - The client builds it; you do not construct one yourself.
 *
 * @example
 * ```ts
 * pool.on('error', err => {
 *   if (err instanceof ConnectionLostError)
 *     log.warn('pooled connection lost', err.processID);
 *   else log.error('could not open a connection', err);
 * });
 * ```
 */
/* `code` exists because `instanceof` fails across duplicated copies of
   the package and is awkward from JavaScript. It reads the way
   `DatabaseError.code` does. The server cannot report that its own
   connection went away, so there is no ambiguity about where a code of
   this value came from.

   The message deliberately says nothing else: it matches what other
   drivers report for the same event, so code that branches on it keeps
   working. What happened to this connection is on the object instead. A
   clean FIN leaves no `cause`. */
export class ConnectionLostError extends Error {
  /**
   * SQLSTATE 08006, `connection_failure`. Synthesized here rather than
   * received - see the class doc.
   */
  readonly code: string = '08006';
  /** The backend's process id, as it was before the connection reset. */
  readonly processID?: number;
  /**
   * True when postgrejs-gateway ended the session this connection belonged
   * to: a `close({ logout: true })` on another connection of the session,
   * or the session was revoked. The token is forgotten, and the connection
   * does not reconnect; the next connection logs in again.
   *
   * Added in 3.18.0.
   */
  readonly sessionEnded: boolean;

  /**
   * Creates the error. The client calls this; you do not. The message is
   * always `Connection terminated unexpectedly`.
   *
   * @param processID - The backend's process id.
   * @param cause - The socket error that closed the connection, if any.
   * @param sessionEnded - Whether a gateway ended the session.
   */
  constructor(processID?: number, cause?: unknown, sessionEnded = false) {
    super('Connection terminated unexpectedly');
    this.name = 'ConnectionLostError';
    this.processID = processID;
    this.sessionEnded = sessionEnded;
    // Assigned rather than passed to the constructor, as abortError()
    // does - same reason, the option is newer than this package's floor.
    if (cause !== undefined) {
      try {
        (this as { cause?: unknown }).cause = cause;
      } catch {
        /* c8 ignore next */
      }
    }
  }
}
