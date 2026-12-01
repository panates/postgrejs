/* node:path in the browser build: join() builds a Unix socket's path,
   which a browser never connects to. */

export function join(...parts: string[]): string {
  return parts.join('/').replace(/\/{2,}/g, '/');
}

export default { join };
