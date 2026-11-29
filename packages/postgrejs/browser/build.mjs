/**
 * Builds the browser bundle: the driver's own source with every Node
 * module it imports replaced by a browser stand-in, as one ES module.
 *
 * Run as a script (the package's build does) to write
 * `build/browser/index.js`; the tests import `buildBrowser()` to build
 * into a directory of their own.
 */
/* Bundled at build time, rather than left to each user's bundler, so a
   browser user needs nothing beyond `postgrejs` itself: webpack 5 and
   Vite polyfill no Node modules by default, and the polyfills used here -
   buffer, events, readable-stream - are development dependencies, so a
   Node install never downloads them. The package's `browser` export
   condition points bundlers at the output. */
import { createRequire } from 'node:module';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { build } from 'esbuild';

const here = path.dirname(fileURLToPath(import.meta.url));
const pkg = path.resolve(here, '..');
const require = createRequire(path.join(pkg, 'package.json'));
const shim = name => path.join(here, 'shims', name);

/*
 * Every Node module the driver or its dependencies import, and what
 * replaces it. Bare and `node:`-prefixed spellings are both listed
 * because both occur - the driver's own source mixes them, and
 * lightning-pool, power-tasks and @jsopen/objects use the bare ones.
 */
const nodeModules = {
  buffer: require.resolve('buffer/'),
  events: require.resolve('events/'),
  stream: require.resolve('readable-stream'),
  crypto: shim('crypto.ts'),
  net: shim('net.ts'),
  tls: shim('tls.ts'),
  os: shim('os.ts'),
  path: shim('path.ts'),
  perf_hooks: shim('perf-hooks.ts'),
  diagnostics_channel: shim('diagnostics-channel.ts'),
};
const alias = {
  // Imported lazily and only on Cloudflare's runtime. Replaced rather than
  // left external: an import left in the output is one every bundler that
  // later takes in this file would try, and fail, to resolve.
  'cloudflare:sockets': shim('cloudflare-sockets.ts'),
};
for (const [name, target] of Object.entries(nodeModules)) {
  alias[name] = target;
  alias[`node:${name}`] = target;
}

/**
 * Writes the bundle.
 *
 * @param {{ outfile: string, minify?: boolean }} options Where to write it,
 *   and whether to minify.
 * @returns {Promise<import('esbuild').Metafile>} What went into it.
 */
export async function buildBrowser({ outfile, minify = false }) {
  const result = await build({
    entryPoints: [path.join(pkg, 'src/index.ts')],
    outfile,
    bundle: true,
    platform: 'browser',
    format: 'esm',
    target: 'es2022',
    minify,
    alias,
    inject: [shim('globals.ts')],
    metafile: true,
    logLevel: 'warning',
  });
  return result.metafile;
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  await buildBrowser({ outfile: path.join(pkg, 'build/browser/index.js') });
}
