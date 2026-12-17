import assert from 'node:assert/strict';
import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { after, before, test } from 'node:test';
import { pathToFileURL } from 'node:url';
import { SourceMap, SourceMapError } from '../src/sourcemap.js';
import { displayPath, findRepositoryRoot, originalDisplayPath, SourceResolver } from '../src/sources.js';

/**
 * Generated line 0: column 0 → a.ts 1:1, column 9 → a.ts 5:3.
 * Generated line 1: no mappings.
 * Generated line 2: column 4 → b.ts 2:1.
 */
const MAPPINGS = 'AAAA,SAIE;;ICHF';
const MAP = JSON.stringify({ version: 3, sources: ['a.ts', 'b.ts'], sourceRoot: '', names: [], mappings: MAPPINGS });

test('a generated position resolves to the mapping that covers it', () => {
  const map = SourceMap.parse(MAP);
  assert.equal(map.segmentCount, 3);
  assert.deepEqual(map.originalPositionFor(0, 0), { source: 'a.ts', line: 1 });
  assert.deepEqual(map.originalPositionFor(0, 8), { source: 'a.ts', line: 1 });
  assert.deepEqual(map.originalPositionFor(0, 9), { source: 'a.ts', line: 5 });
  assert.deepEqual(map.originalPositionFor(0, 500), { source: 'a.ts', line: 5 });
  assert.deepEqual(map.originalPositionFor(2, 0), { source: 'b.ts', line: 2 }, 'before the first mapping of a line');
  assert.deepEqual(map.originalPositionFor(2), { source: 'b.ts', line: 2 }, 'no column: first mapping of the line');
  assert.equal(map.originalPositionFor(1, 0), undefined);
  assert.equal(map.originalPositionFor(9, 0), undefined);
});

test('a broken source map is refused, not half read', () => {
  assert.throws(() => SourceMap.parse('{'), SourceMapError);
  assert.throws(() => SourceMap.parse('[]'), SourceMapError);
  assert.throws(() => SourceMap.parse(JSON.stringify({ version: 2, sources: [], mappings: '' })), SourceMapError);
  assert.throws(() => SourceMap.parse(JSON.stringify({ version: 3, sections: [] })), SourceMapError);
  assert.throws(() => SourceMap.parse(JSON.stringify({ version: 3, sources: ['a'], mappings: 'A!AA' })), SourceMapError);
  assert.throws(() => SourceMap.parse(JSON.stringify({ version: 3, sources: ['a'], mappings: 'AAAA,AEAA' })), SourceMapError);
});

test('paths are relative to the root and dependencies read node_modules/pkg/file', () => {
  assert.equal(displayPath('/repo/services/api/dist/main.js', '/repo'), 'services/api/dist/main.js');
  assert.equal(displayPath('/elsewhere/main.js', '/repo'), '/elsewhere/main.js');
  assert.equal(displayPath('/repo/node_modules/pg/lib/client.js', '/repo'), 'node_modules/pg/lib/client.js');
  assert.equal(
    displayPath('/repo/node_modules/.pnpm/pg@8.11.0/node_modules/pg/lib/client.js', '/repo'),
    'node_modules/pg/lib/client.js',
  );
});

test('a sources entry resolves against sourceRoot and the map location', () => {
  assert.equal(originalDisplayPath('../src/main.ts', '', '/repo/app/dist', '/repo'), 'app/src/main.ts');
  assert.equal(originalDisplayPath('main.ts', '../src/', '/repo/app/dist', '/repo'), 'app/src/main.ts');
  assert.equal(originalDisplayPath('/repo/app/src/main.ts', 'ignored', '/repo/app/dist', '/repo'), 'app/src/main.ts');
  assert.equal(originalDisplayPath('file:///repo/app/src/main.ts', '', '/x', '/repo'), 'app/src/main.ts');
  assert.equal(originalDisplayPath('webpack://api/./src/main.ts', '', '/repo/dist', '/repo'), 'src/main.ts');
  assert.equal(
    originalDisplayPath('webpack://api/./node_modules/pg/lib/client.js', '', '/repo/dist', '/repo'),
    'node_modules/pg/lib/client.js',
  );
  assert.equal(originalDisplayPath('webpack://api/../outside.ts', '', '/repo/dist', '/repo'), undefined);
  assert.equal(originalDisplayPath('https://cdn.example/x.ts', '', '/repo/dist', '/repo'), undefined);
});

let directory: string;
before(async () => {
  directory = await mkdtemp(path.join(os.tmpdir(), 'miatu-probe-sources-'));
  await mkdir(path.join(directory, '.git'));
  await mkdir(path.join(directory, 'dist'));
  await mkdir(path.join(directory, 'node_modules', 'dep'), { recursive: true });
});
after(async () => {
  await rm(directory, { recursive: true, force: true });
});

async function script(name: string, trailer: string): Promise<string> {
  const file = path.join(directory, 'dist', name);
  await writeFile(file, `"use strict";\nconsole.log(1);\n${trailer}`);
  return pathToFileURL(file).href;
}

const MAP_TO_SRC = JSON.stringify({
  version: 3,
  sources: ['../src/a.ts', '../src/b.ts'],
  names: [],
  mappings: MAPPINGS,
});

test('a script with a source map file reports the original path and line', async () => {
  await writeFile(path.join(directory, 'dist', 'file.js.map'), MAP_TO_SRC);
  const url = await script('file.js', '//# sourceMappingURL=file.js.map\n');
  const resolver = new SourceResolver({ root: directory });
  await resolver.prepare([url]);

  assert.deepEqual(resolver.position(url, 0, 9), { filename: 'src/a.ts', line: 5 });
  assert.deepEqual(resolver.position(url, 2, 4), { filename: 'src/b.ts', line: 2 });
  assert.deepEqual(resolver.position(url, 1, 0), { filename: 'dist/file.js', line: 2 }, 'unmapped line: built path');
  assert.equal(resolver.stats().mapsLoaded, 1);
});

test('an inline base64 source map is read from the script itself', async () => {
  const inline = Buffer.from(MAP_TO_SRC).toString('base64');
  const url = await script('inline.js', `//# sourceMappingURL=data:application/json;charset=utf-8;base64,${inline}`);
  const resolver = new SourceResolver({ root: directory });
  await resolver.prepare([url]);
  assert.deepEqual(resolver.position(url, 0, 0), { filename: 'src/a.ts', line: 1 });
});

test('every source-map failure falls back to the built path', async () => {
  const missing = await script('missing.js', '//# sourceMappingURL=nowhere.js.map\n');
  await writeFile(path.join(directory, 'dist', 'broken.js.map'), '{"version":3,');
  const broken = await script('broken.js', '//# sourceMappingURL=broken.js.map\n');
  await writeFile(path.join(directory, 'dist', 'big.js.map'), MAP_TO_SRC);
  const big = await script('big.js', '//# sourceMappingURL=big.js.map\n');
  const plain = await script('plain.js', '');
  const gone = pathToFileURL(path.join(directory, 'dist', 'deleted.js')).href;

  const resolver = new SourceResolver({ root: directory, maxMapBytes: 16 });
  await resolver.prepare([missing, broken, big, plain, gone, 'node:internal/timers', 'evalmachine.<anonymous>']);

  assert.deepEqual(resolver.position(missing, 0, 0), { filename: 'dist/missing.js', line: 1 });
  assert.deepEqual(resolver.position(broken, 0, 0), { filename: 'dist/broken.js', line: 1 });
  assert.deepEqual(resolver.position(big, 0, 0), { filename: 'dist/big.js', line: 1 }, 'over the size cap');
  assert.deepEqual(resolver.position(plain, 4, 2), { filename: 'dist/plain.js', line: 5 });
  assert.deepEqual(resolver.position(gone, 0, 0), { filename: 'dist/deleted.js', line: 1 });
  assert.deepEqual(resolver.position('node:internal/timers', 622, 0), { filename: 'node:internal/timers', line: 623 });
  assert.equal(resolver.stats().mapsLoaded, 0);
  assert.equal(resolver.stats().mapsFailed, 4);
});

test('a decoded-map budget stops further maps from loading', async () => {
  await writeFile(path.join(directory, 'dist', 'first.js.map'), MAP_TO_SRC);
  await writeFile(path.join(directory, 'dist', 'second.js.map'), MAP_TO_SRC);
  const first = await script('first.js', '//# sourceMappingURL=first.js.map\n');
  const second = await script('second.js', '//# sourceMappingURL=second.js.map\n');
  const resolver = new SourceResolver({ root: directory, mapCacheBytes: 60 });
  await resolver.prepare([first, second]);
  assert.equal(resolver.position(first, 0, 0).filename, 'src/a.ts');
  assert.equal(resolver.position(second, 0, 0).filename, 'dist/second.js');
});

test('a dependency is never source-mapped and reads node_modules/pkg/file', async () => {
  const file = path.join(directory, 'node_modules', 'dep', 'index.js');
  await writeFile(path.join(directory, 'node_modules', 'dep', 'index.js.map'), MAP_TO_SRC);
  await writeFile(file, 'module.exports = 1;\n//# sourceMappingURL=index.js.map\n');
  const resolver = new SourceResolver({ root: directory });
  await resolver.prepare([pathToFileURL(file).href, file]);
  assert.deepEqual(resolver.position(pathToFileURL(file).href, 0, 0), { filename: 'node_modules/dep/index.js', line: 1 });
  assert.deepEqual(resolver.position(file, 0, 0), { filename: 'node_modules/dep/index.js', line: 1 }, 'CommonJS: a bare path');
  assert.equal(resolver.stats().mapsLoaded, 0);
});

test('the root is the nearest directory with .git, else the starting directory', async () => {
  assert.equal(findRepositoryRoot(path.join(directory, 'dist')), directory);
  const bare = await mkdtemp(path.join(os.tmpdir(), 'miatu-probe-bare-'));
  try {
    assert.equal(findRepositoryRoot(bare), bare);
  } finally {
    await rm(bare, { recursive: true, force: true });
  }
});
