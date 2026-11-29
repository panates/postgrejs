/* cloudflare:sockets in the browser build. The driver imports it lazily
   and only on Cloudflare's runtime; left as a real import, every
   bundler that later bundles this file would try to resolve it and
   fail. */

export function connect(): never {
  throw new Error('cloudflare:sockets is not available in a browser');
}
