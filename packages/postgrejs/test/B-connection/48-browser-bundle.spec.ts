import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { pathToFileURL } from 'node:url';
import { expect } from 'expect';
import { buildBrowser } from '../../browser/build.mjs';
import { startWsRelay, type WsRelay } from '../_support/ws-relay.js';

/**
 * The browser build itself: bundled with every Node module replaced, then
 * loaded and connected through a WebSocket relay. It runs here on Node,
 * which has the globals a browser has - WebSocket, WebCrypto, TextEncoder
 * - and the shims do not replace Node's own Buffer or process; what this
 * proves is that the bundle has nothing left that needs Node to resolve.
 */
describe('Browser build', function () {
  this.timeout(30000);
  let dir: string;
  let outfile: string;
  let pg: typeof import('postgrejs');
  let relay: WsRelay;

  before(async function () {
    if (!(globalThis as any).WebSocket || process.versions.bun)
      return this.skip();
    dir = mkdtempSync(path.join(tmpdir(), 'postgrejs-browser-'));
    // .mjs, so the test runner's TypeScript loader leaves it as the ES module
    // it is instead of rewriting it.
    outfile = path.join(dir, 'index.mjs');
    await buildBrowser({ outfile });
    pg = await import(pathToFileURL(outfile).href);
    relay = await startWsRelay();
  });

  after(async () => {
    await relay?.close();
    if (dir) rmSync(dir, { recursive: true, force: true });
  });

  it('should import nothing from Node', () => {
    const code = readFileSync(outfile, 'utf8');
    const imports = [
      ...code.matchAll(
        /\bfrom\s+["']([^"']+)["']|\bimport\(\s*["']([^"']+)["']/g,
      ),
    ].map(m => m[1] || m[2]);
    // Not even cloudflare:sockets: a consumer's bundler would try to
    // resolve any import left here and fail.
    expect(imports).toStrictEqual([]);
    expect(code).not.toMatch(
      /require\(\s*["'](node:)?(net|tls|crypto|os|stream|events|buffer)["']\s*\)/,
    );
    // Nor a computed one: the Workers socket, which builds its
    // cloudflare:sockets specifier at run time, is replaced outright.
    expect(code).not.toMatch(/["']sockets["']/);
  });

  it('should be minified, with class names kept', () => {
    const code = readFileSync(outfile, 'utf8');
    // The unminified bundle is over 850 kB.
    expect(code.length).toBeLessThan(500 * 1024);
    expect(new pg.Connection({ host: relay.url }).constructor.name).toBe(
      'Connection',
    );
  });

  it('should connect and query through a WebSocket', async () => {
    const connection = new pg.Connection({
      host: relay.url,
      port: 1,
    });
    await connection.connect();
    try {
      const r = await connection.query(
        'select $1::int4 + 1 as n, $2::text as t',
        {
          params: [41, 'çğüşöı 🐘'],
          objectRows: true,
        },
      );
      expect(r.rows?.[0]).toStrictEqual({ n: 42, t: 'çğüşöı 🐘' });
    } finally {
      await connection.close(0);
    }
  });

  it('should explain that a browser needs a WebSocket host', async () => {
    const connection = new pg.Connection({ host: '127.0.0.1' });
    await expect(connection.connect()).rejects.toThrow(
      /set host to the ws:\/\/ or wss:\/\/ address/i,
    );
  });

  it('should log in with MD5, using its own MD5', async function () {
    const user = process.env.LOGIN_MD5;
    if (!user) return this.skip();
    const connection = new pg.Connection({
      host: relay.url,
      user,
      password: user,
    });
    /* Through an agent the proxy relays only SCRAM and token logins, and
       answers a server that asks for an MD5 password with an error of its
       own (the proxy's `method_refused`). */
    if (process.env.PGAGENT_BIN || process.env.PGAGENT_EXTENSION) {
      await expect(connection.connect()).rejects.toThrow(
        `login refused for role "${user}"`,
      );
      return;
    }
    await connection.connect();
    await connection.close(0);
  });

  it('should log in with SCRAM, using WebCrypto', async function () {
    const user = process.env.LOGIN_SCRAM;
    if (!user) return this.skip();
    const connection = new pg.Connection({
      host: relay.url,
      user,
      password: user,
    });
    await connection.connect();
    await connection.close(0);
  });
});
