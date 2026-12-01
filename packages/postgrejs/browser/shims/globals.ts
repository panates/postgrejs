import { Buffer } from 'buffer';

/* Injected at the top of the browser build. The driver uses the Buffer
   global throughout, as Node code does, and reads process.env in one
   place; a browser has neither. Neither assignment replaces a global
   that already exists, so the build also runs unchanged on Node, Bun and
   Deno. */
const g = globalThis as any;
g.Buffer ??= Buffer;
g.process ??= {
  env: {},
  versions: {},
  nextTick: (fn: (...args: unknown[]) => void, ...args: unknown[]) =>
    queueMicrotask(() => fn(...args)),
};
