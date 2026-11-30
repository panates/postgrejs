/* node:diagnostics_channel in the browser build. A browser has no such
   module and nothing to subscribe with, so every channel reports no
   subscribers and the traced call simply runs. The driver checks
   hasSubscribers before publishing, so none of this does any work. */

const noop = (): void => {
  /* no subscribers */
};

function channel(name: string) {
  return {
    name,
    hasSubscribers: false,
    publish: noop,
    subscribe: noop,
    unsubscribe: noop,
  };
}

function tracingChannel(name: string) {
  const sub = (event: string) => channel(`tracing:${name}:${event}`);
  return {
    start: sub('start'),
    end: sub('end'),
    asyncStart: sub('asyncStart'),
    asyncEnd: sub('asyncEnd'),
    error: sub('error'),
    hasSubscribers: false,
    subscribe: noop,
    unsubscribe: noop,
    traceSync: <T>(
      fn: (...a: any[]) => T,
      _ctx?: unknown,
      thisArg?: unknown,
      ...args: any[]
    ) => fn.apply(thisArg, args),
    tracePromise: <T>(
      fn: (...a: any[]) => Promise<T>,
      _ctx?: unknown,
      thisArg?: unknown,
      ...args: any[]
    ) => fn.apply(thisArg, args),
  };
}

export { channel, tracingChannel };
export default { channel, tracingChannel };
