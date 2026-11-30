import { readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { expect } from 'expect';

const pkgDir = path.resolve(
  path.dirname(fileURLToPath(import.meta.url)),
  '../..',
);

/**
 * Which file each kind of consumer gets from `import 'postgrejs'`. A
 * bundler walks the export conditions in the order package.json lists
 * them and takes the first it recognises, so the order decides as much
 * as the keys do.
 */
describe('Package exports', () => {
  const exportsOfRoot = JSON.parse(
    readFileSync(path.join(pkgDir, 'package.json'), 'utf8'),
  ).exports['.'];

  function resolve(entry: unknown, conditions: string[]): string | undefined {
    if (typeof entry === 'string') return entry;
    for (const [key, value] of Object.entries(entry as object))
      if (key === 'default' || conditions.includes(key))
        return resolve(value, conditions);
    return undefined;
  }

  it('should give Node the Node build', () => {
    expect(resolve(exportsOfRoot, ['node', 'import'])).toStrictEqual(
      './index.js',
    );
  });

  it('should give a browser bundler the browser build', () => {
    // Vite, webpack and esbuild with platform browser.
    expect(resolve(exportsOfRoot, ['browser', 'import'])).toStrictEqual(
      './browser/index.js',
    );
  });

  it('should give Cloudflare Workers the Node build, though wrangler also asks for browser', () => {
    // wrangler's conditions: workerd, worker, browser. Under nodejs_compat
    // a Worker can open TCP, which the browser build refuses to.
    expect(
      resolve(exportsOfRoot, ['workerd', 'worker', 'browser', 'import']),
    ).toStrictEqual('./index.js');
  });

  it('should give an edge runtime without TCP the browser build', () => {
    // Next.js's edge runtime asks for edge-light, worker, browser; it has
    // fetch and WebSocket but no sockets, so a WebSocket host is its only way in.
    expect(
      resolve(exportsOfRoot, ['edge-light', 'worker', 'browser', 'import']),
    ).toStrictEqual('./browser/index.js');
  });
});
