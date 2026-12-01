/* node:perf_hooks in the browser build: a browser has the same object as
   a global. */

export const performance = globalThis.performance;

export default { performance };
