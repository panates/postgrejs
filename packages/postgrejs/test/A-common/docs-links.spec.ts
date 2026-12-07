import { existsSync, readdirSync, readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { expect } from 'expect';
import { renderMethodology } from '../../benchmark/report/render-markdown.js';

const root = path.resolve(
  path.dirname(fileURLToPath(import.meta.url)),
  '../../../..',
);
const docs = path.join(root, 'docs');

/** The relative link targets in a piece of Markdown, outside code. */
function relativeLinks(markdown: string): string[] {
  const prose = markdown.replace(/```[\s\S]*?```/g, '').replace(/`[^`]*`/g, '');
  return [...prose.matchAll(/\]\(([^)\s]+)\)/g)]
    .map(m => m[1].split('#')[0])
    .filter(target => target && !/^[a-z]+:/i.test(target));
}

/** The targets among `links` that name no file, read from `dir`. */
function missing(dir: string, links: string[]): string[] {
  return links.filter(target => !existsSync(path.resolve(dir, target)));
}

/*
 * The benchmark pages linked `./benchmark/README.md`, which from docs/
 * names a file that never existed: the README is in the driver's package.
 * The pages are generated, so the generator's own text is checked as well
 * as what is in docs/ now.
 */
describe('docs links', () => {
  it('should point every relative link in docs/ at a file', () => {
    const files = readdirSync(docs, { recursive: true, encoding: 'utf8' })
      .filter(f => f.endsWith('.md'))
      .map(f => path.join(docs, f));
    const broken = files.flatMap(file =>
      missing(
        path.dirname(file),
        relativeLinks(readFileSync(file, 'utf8')),
      ).map(target => `${path.relative(root, file)}: ${target}`),
    );
    expect(broken).toStrictEqual([]);
  });

  it('should give the benchmark pages links that resolve from docs/', () => {
    const links = relativeLinks(renderMethodology());
    expect(links).toContain('../packages/postgrejs/benchmark/README.md');
    expect(missing(docs, links)).toStrictEqual([]);
  });
});
