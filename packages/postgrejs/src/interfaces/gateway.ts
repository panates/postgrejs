/**
 * Where a connection through postgrejs-gateway keeps its session token.
 *
 * The gateway hands the token out when a connection logs in, and renews it
 * while the connection is open. Every later connection that presents it
 * joins the same gateway session instead of starting a new one: the other
 * connections of a `Pool`, a reconnect, and a reloaded page when the store
 * outlives it.
 *
 * Without a store of your own, each `Connection` keeps its token in memory,
 * and a `Pool` keeps one for all of its connections. Pass a store to keep
 * it somewhere else, `sessionStorage` for example, so a reload stays in the
 * same session. Anything that can read that place can then read the token,
 * a script injected into the page included.
 *
 * A store is meant for one role and one database. The gateway refuses a
 * token presented for another, and the connection then forgets it and logs
 * in without one.
 *
 * @example
 * ```ts
 * const gatewayTokenStore: GatewayTokenStore = {
 *   get: () => sessionStorage.getItem('pg-token') ?? undefined,
 *   set: token =>
 *     token
 *       ? sessionStorage.setItem('pg-token', token)
 *       : sessionStorage.removeItem('pg-token'),
 * };
 * ```
 *
 * Added in 3.18.0.
 */
export interface GatewayTokenStore {
  /** The token to present, or undefined when there is none. */
  get(): string | undefined;
  /**
   * Keeps a new token, or forgets the token when given undefined.
   *
   * @param token - The token the gateway sent, or undefined.
   */
  set(token: string | undefined): void;
}

/**
 * What a `reconnect` hook is told about a connection that closed on its
 * own.
 *
 * Added in 3.18.0.
 */
export interface ReconnectContext {
  /** 1 for the first try after the loss, then one more for each failure. */
  attempt: number;
  /**
   * Why the connection is closed: the `ConnectionLostError` on the first
   * attempt, then the error the last try failed with.
   */
  error: Error;
  /**
   * Whether a transaction was open when the connection was lost. Its work
   * is gone, and a new connection does not bring it back.
   */
  inTransaction: boolean;
}

/**
 * Decides whether a `Connection` whose socket closed on its own opens
 * again: return the delay in milliseconds before the next try, or `false`
 * to leave the connection closed.
 *
 * Added in 3.18.0.
 *
 * @param context - The attempt, the error and whether a transaction was
 *   open.
 * @returns The delay in milliseconds, or `false`.
 */
export type ReconnectHook = (
  context: ReconnectContext,
) => number | false | Promise<number | false>;

/**
 * What `close()` on a `Connection` or a `Pool` is told.
 *
 * Added in 3.18.0.
 */
export interface CloseOptions {
  /**
   * How long, in milliseconds, to wait for running queries before closing
   * anyway. The two `close()` methods differ when it is left out:
   * `Connection.close()` does not wait at all, and `Pool.close()` waits
   * 10 seconds.
   *
   * @defaultValue `0` for `Connection.close()`, `10000` for `Pool.close()`
   */
  terminateWait?: number;
  /**
   * Ends the postgrejs-gateway session as well, so the token no longer
   * opens a connection, and forgets the token. Only a connection through
   * a gateway has a session to end; elsewhere this changes nothing.
   *
   * @defaultValue false
   */
  logout?: boolean;
}

/**
 * The event a `Connection` or a `Pool` emits once it has opened again after
 * a loss.
 *
 * Added in 3.18.0.
 */
export interface ReconnectEvent {
  /** Which attempt succeeded, counting from 1. */
  attempt: number;
}
