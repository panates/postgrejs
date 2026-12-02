import { readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { expect } from 'expect';
import { toNpmReadme } from '../../../../support/npm-readme.mjs';

const root = path.resolve(
  path.dirname(fileURLToPath(import.meta.url)),
  '../../../..',
);

describe('npm README', () => {
  it('should drop the dark-theme links and unmark the light ones', () => {
    const github =
      '<a href="https://x.test/a#gh-light-mode-only"><img src="a-light.svg" alt="A"></a>' +
      '<a href="https://x.test/a#gh-dark-mode-only"><img src="a-dark.svg" alt="A"></a><br>\n' +
      '<a href="https://x.test/b"><img src="b.svg" alt="B"></a>';
    expect(toNpmReadme(github)).toStrictEqual(
      '<a href="https://x.test/a"><img src="a-light.svg" alt="A"></a><br>\n' +
        '<a href="https://x.test/b"><img src="b.svg" alt="B"></a>',
    );
  });

  it('should leave one light link per integration card in the real README', () => {
    const npm = toNpmReadme(readFileSync(path.join(root, 'README.md'), 'utf8'));
    const logos = [
      ...npm.matchAll(
        /<a href="https:\/\/www\.postgrejs\.com\/docs\/integrations\/([a-z-]+)"><img src="([^"]+)"/g,
      ),
    ];
    expect(logos.map(m => m[1])).toStrictEqual([
      'sqb',
      'joist',
      'knex',
      'kysely',
      'drizzle',
      'typeorm',
      'prisma',
      'mikro-orm',
    ]);
    for (const [, , src] of logos) expect(src).not.toMatch(/-dark\./);
    expect(npm).not.toMatch(/href="[^"]*#gh-(dark|light)-mode-only"/);
  });

  it('should list one card per runtime under Runs Where You Run', () => {
    const readme = readFileSync(path.join(root, 'README.md'), 'utf8');
    const section = readme.slice(
      readme.indexOf('### Runs Where You Run'),
      readme.indexOf('</table>', readme.indexOf('### Runs Where You Run')),
    );
    const cards = [
      ...section.matchAll(/<b><a href="([^"]+)">([^<]+)<\/a><\/b>/g),
    ];
    expect(cards.map(m => m[2])).toStrictEqual([
      'Node.js',
      'Bun',
      'Cloudflare Workers',
      'Web Browsers',
    ]);
    expect(cards[3][1]).toStrictEqual(
      'https://www.postgrejs.com/docs/guides/browsers',
    );
    const browsers = [
      ...section.matchAll(
        /<img src="https:\/\/www\.postgrejs\.com\/img\/browser-([a-z]+)\.svg"/g,
      ),
    ];
    expect(browsers.map(m => m[1])).toStrictEqual([
      'chrome',
      'firefox',
      'safari',
      'edge',
    ]);
  });
});
