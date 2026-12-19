import assert from 'node:assert/strict';
import { mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { pathToFileURL } from 'node:url';
import { convertProfile, type CpuProfile } from '../src/convert.js';
import { encodeProfile } from '../src/pprof.js';
import { readDebugId, SourceResolver } from '../src/sources.js';
import { decodeProfile } from './pprof-decode.js';

const DEBUG_ID = '85314830-023F-4CF1-A267-535F4E37BB17';

test('the debugId comment of a script is read', () => {
  assert.equal(readDebugId(Buffer.from(`f();\n//# debugId=${DEBUG_ID}\n`)), DEBUG_ID.toLowerCase());
  assert.equal(readDebugId(Buffer.from('f();\n')), undefined);
  assert.equal(readDebugId(Buffer.from('//# debugId=nope!')), undefined);
});

test('frames of a bundled script point at a mapping carrying its debug id', async () => {
  const directory = mkdtempSync(path.join(tmpdir(), 'miatu-debugid-'));
  const bundle = path.join(directory, 'bundle.js');
  const map = { version: 3, sources: ['../src/app.ts'], mappings: 'AAAA', debugId: DEBUG_ID };
  writeFileSync(
    bundle,
    `function work(){}\n//# debugId=${DEBUG_ID}\n//# sourceMappingURL=data:application/json;base64,${Buffer.from(JSON.stringify(map)).toString('base64')}\n`,
  );
  const url = pathToFileURL(bundle).href;
  const sources = new SourceResolver({ root: directory });
  await sources.prepare([url]);
  assert.equal(sources.script(url)?.debugId, DEBUG_ID.toLowerCase());

  const profile: CpuProfile = {
    nodes: [
      { id: 1, callFrame: { functionName: '(root)', url: '', lineNumber: -1, columnNumber: -1 }, children: [2] },
      { id: 2, callFrame: { functionName: 'work', url, lineNumber: 0, columnNumber: 0 } },
    ],
    startTime: 0,
    endTime: 20_000,
    samples: [2],
    timeDeltas: [10_000],
  };
  const { pprof } = convertProfile({ profile, startEpochMs: 0, intervalMicros: 10_000, frames: sources });
  const decoded = decodeProfile(encodeProfile(pprof));
  assert.deepEqual(decoded.mappings, [{ filename: 'bundle.js', buildId: DEBUG_ID.toLowerCase() }]);
  assert.deepEqual(decoded.leafMappings, ['bundle.js']);
});
