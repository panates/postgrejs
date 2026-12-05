import type { GatewayTokenStore } from '../interfaces/gateway.js';

/**
 * A `GatewayTokenStore` that keeps the token in memory: what a connection
 * uses when it is given no store of its own.
 *
 * @internal
 */
export class MemoryTokenStore implements GatewayTokenStore {
  protected _token?: string;

  get(): string | undefined {
    return this._token;
  }

  set(token: string | undefined): void {
    this._token = token;
  }
}
