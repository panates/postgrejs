import { readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { build } from 'esbuild';
import { expect } from 'expect';

const pkgDir = path.resolve(
  path.dirname(fileURLToPath(import.meta.url)),
  '../..',
);

/**
 * What an application's bundler meets when it takes the driver in - for
 * a Lambda function, say, built with esbuild. The driver's dependencies
 * stay external, as they would be resolved from node_modules anyway; the
 * point is everything the driver's own code asks a bundler to resolve.
 */
describe('Bundling the driver for Node', () => {
  it('should not ask the bundler to resolve cloudflare:sockets', async () => {
    const pkg = JSON.parse(
      readFileSync(path.join(pkgDir, 'package.json'), 'utf8'),
    );
    const result = await build({
      entryPoints: [path.join(pkgDir, 'src/index.ts')],
      bundle: true,
      platform: 'node',
      format: 'esm',
      write: false,
      logLevel: 'silent',
      external: Object.keys(pkg.dependencies),
    }).catch(e => e as { errors: { text: string }[] });
    expect(
      'errors' in result ? result.errors.map(e => e.text) : [],
    ).toStrictEqual([]);
  });
});
