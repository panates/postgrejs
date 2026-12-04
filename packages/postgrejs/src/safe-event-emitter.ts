import { EventEmitter } from 'events';

/**
 * An `EventEmitter` whose listeners cannot take the process down.
 *
 * `T` is the event map: each event name with the arguments its listeners
 * receive, as Node's own typed `EventEmitter<T>` takes it.
 */
/* A listener that throws would otherwise escape into whatever was
   emitting - the socket's own data handler, more often than not - and an
   `error` event with nobody listening would throw by definition. */
export class SafeEventEmitter<
  T extends Record<keyof T, any[]> = any,
> extends EventEmitter<T> {
  override emit(event: string | symbol, ...args: any[]): boolean {
    try {
      if (event === 'error' && !this.listenerCount('error')) return false;
      return super.emit(event as any, ...(args as any));
    } catch {
      return false;
    }
  }
}
