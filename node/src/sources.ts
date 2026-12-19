/**
 * Where a V8 call frame lives in the repository: the built path of a script
 * and, when it carries a source map, the original source and line.
 */
import { existsSync } from 'node:fs';
import { readFile, stat } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { SourceMap } from './sourcemap.js';

export const DEFAULT_MAX_MAP_BYTES = 20 * 1024 * 1024;
export const DEFAULT_MAX_SCRIPT_BYTES = 40 * 1024 * 1024;
export const DEFAULT_MAP_CACHE_BYTES = 16 * 1024 * 1024;

/** Scripts remembered; past it a frame keeps the URL V8 gave. */
const MAX_SCRIPTS = 20_000;
const NODE_MODULES_SEGMENT = '/node_modules/';
const NEWLINE = 10;
const MAPPING_URL_MARKER = 'sourceMappingURL=';
const BUNDLER_SOURCE = /^(?:webpack|webpack-internal|rspack|turbopack):\/\/[^/]*\//;
const URL_SCHEME = /^[a-zA-Z][a-zA-Z0-9+.-]+:/;
const DATA_URL = /^data:application\/json[^,]*,/;

export interface FramePosition {
  readonly filename: string;
  /** 1-based, 0 when unknown. */
  readonly line: number;
}

export interface SourceStats {
  readonly scripts: number;
  readonly mapsLoaded: number;
  readonly mapsFailed: number;
  readonly mapBytes: number;
}

export interface SourceResolverOptions {
  readonly root: string;
  readonly maxMapBytes?: number;
  readonly maxScriptBytes?: number;
  readonly mapCacheBytes?: number;
}

interface Script {
  readonly filename: string;
  readonly map?: SourceMap;
  readonly mapDirectory?: string;
  readonly lineCount?: number;
  readonly debugId?: string;
  readonly positions: Map<string, FramePosition>;
}

/** The nearest directory at or above `from` that holds `.git`, else `from`. */
export function findRepositoryRoot(from: string): string {
  let directory = path.resolve(from);
  for (;;) {
    if (existsSync(path.join(directory, '.git'))) return directory;
    const parent = path.dirname(directory);
    if (parent === directory) return path.resolve(from);
    directory = parent;
  }
}

function toPosix(value: string): string {
  return path.sep === '\\' ? value.replaceAll('\\', '/') : value;
}

/** `file://` stripped; `undefined` for anything that is not a file on disk. */
export function scriptPathFromUrl(url: string): string | undefined {
  if (url.startsWith('file://')) {
    try {
      return fileURLToPath(url);
    } catch {
      return undefined;
    }
  }
  return path.isAbsolute(url) ? url : undefined;
}

function fromNodeModules(posixPath: string): string | undefined {
  const index = posixPath.lastIndexOf(NODE_MODULES_SEGMENT);
  return index < 0 ? undefined : posixPath.slice(index + 1);
}

/** A dependency reads `node_modules/pkg/file.js`; anything else is relative to the root when inside it. */
export function displayPath(absolutePath: string, root: string): string {
  const posix = toPosix(absolutePath);
  const dependency = fromNodeModules(posix);
  if (dependency !== undefined) return dependency;
  const relative = path.relative(root, absolutePath);
  if (relative === '' || relative.startsWith('..') || path.isAbsolute(relative)) return posix;
  return toPosix(relative);
}

/** The path a `sources` entry stands for, or `undefined` when it names no file. */
export function originalDisplayPath(
  source: string,
  sourceRoot: string,
  mapDirectory: string,
  root: string,
): string | undefined {
  const rooted =
    sourceRoot === '' || URL_SCHEME.test(source) || source.startsWith('/')
      ? source
      : `${sourceRoot.replace(/\/+$/, '')}/${source}`;

  const bundled = BUNDLER_SOURCE.exec(rooted);
  if (bundled) {
    const inside = path.posix.normalize(rooted.slice(bundled[0].length));
    if (inside === '.' || inside.startsWith('..')) return undefined;
    return fromNodeModules(`/${inside}`) ?? inside;
  }
  if (rooted.startsWith('file://')) {
    const filePath = scriptPathFromUrl(rooted);
    return filePath === undefined ? undefined : displayPath(filePath, root);
  }
  if (URL_SCHEME.test(rooted)) return undefined;
  return displayPath(path.resolve(mapDirectory, rooted), root);
}

const DEBUG_ID_MARKER = '//# debugId=';
const DEBUG_ID = /^[0-9a-fA-F-]{8,64}/;

/** The `//# debugId=…` comment a bundler leaves at the end of a script. */
export function readDebugId(script: Buffer): string | undefined {
  const marker = script.lastIndexOf(DEBUG_ID_MARKER);
  if (marker < 0) return undefined;
  const start = marker + DEBUG_ID_MARKER.length;
  const match = DEBUG_ID.exec(script.toString('latin1', start, start + 64));
  return match?.[0].toLowerCase();
}

export class SourceResolver {
  private readonly root: string;
  private readonly maxMapBytes: number;
  private readonly maxScriptBytes: number;
  private readonly mapCacheBytes: number;
  private readonly scripts = new Map<string, Script>();
  private mapsLoaded = 0;
  private mapsFailed = 0;
  private mapBytes = 0;

  constructor(options: SourceResolverOptions) {
    this.root = options.root;
    this.maxMapBytes = options.maxMapBytes ?? DEFAULT_MAX_MAP_BYTES;
    this.maxScriptBytes = options.maxScriptBytes ?? DEFAULT_MAX_SCRIPT_BYTES;
    this.mapCacheBytes = options.mapCacheBytes ?? DEFAULT_MAP_CACHE_BYTES;
  }

  stats(): SourceStats {
    return {
      scripts: this.scripts.size,
      mapsLoaded: this.mapsLoaded,
      mapsFailed: this.mapsFailed,
      mapBytes: this.mapBytes,
    };
  }

  /** Loads what `position` needs for these scripts. Never rejects. */
  async prepare(urls: Iterable<string>): Promise<void> {
    for (const url of urls) {
      if (this.scripts.has(url) || this.scripts.size >= MAX_SCRIPTS) continue;
      this.scripts.set(url, await this.load(url));
    }
  }

  /**
   * Where a generated position lives. `line` and `column` are 0-based as V8
   * reports them; without a column the first mapping of the line is used.
   */
  position(url: string, line: number, column?: number): FramePosition {
    const script = this.scripts.get(url);
    if (script === undefined) return { filename: url, line: line + 1 };
    if (script.map === undefined || script.mapDirectory === undefined) {
      return { filename: script.filename, line: line + 1 };
    }
    const key = column === undefined ? `${line}` : `${line}:${column}`;
    const known = script.positions.get(key);
    if (known !== undefined) return known;

    const original = script.map.originalPositionFor(line, column);
    const filename =
      original === undefined
        ? undefined
        : originalDisplayPath(original.source, script.map.sourceRoot, script.mapDirectory, this.root);
    const position =
      original === undefined || filename === undefined
        ? { filename: script.filename, line: line + 1 }
        : { filename, line: original.line };
    script.positions.set(key, position);
    return position;
  }

  /** The script's path as frames show it and its debug id, when known. */
  script(url: string): { filename: string; debugId?: string } | undefined {
    const script = this.scripts.get(url);
    if (script === undefined) return undefined;
    const debugId = script.debugId ?? script.map?.debugId;
    return debugId === undefined ? { filename: script.filename } : { filename: script.filename, debugId };
  }

  /** Lines in the script file, when it was read. */
  lineCount(url: string): number | undefined {
    return this.scripts.get(url)?.lineCount;
  }

  private async load(url: string): Promise<Script> {
    const positions = new Map<string, FramePosition>();
    const scriptPath = scriptPathFromUrl(url);
    if (scriptPath === undefined) return { filename: url, positions };

    const filename = displayPath(scriptPath, this.root);
    if (toPosix(scriptPath).includes(NODE_MODULES_SEGMENT)) return { filename, positions };

    let lineCount: number | undefined;
    try {
      const read = await this.readScript(scriptPath);
      if (read === undefined) return { filename, positions };
      lineCount = read.lineCount;
      const debugId = read.debugId;
      if (read.map === undefined) {
        return debugId === undefined ? { filename, lineCount, positions } : { filename, lineCount, debugId, positions };
      }
      const map = SourceMap.parse(read.map.json);
      if (this.mapBytes + map.byteSize > this.mapCacheBytes) {
        this.mapsFailed++;
        return { filename, lineCount, positions };
      }
      this.mapBytes += map.byteSize;
      this.mapsLoaded++;
      return {
        filename,
        map,
        mapDirectory: read.map.directory,
        lineCount,
        ...(debugId === undefined ? {} : { debugId }),
        positions,
      };
    } catch {
      this.mapsFailed++;
      return lineCount === undefined ? { filename, positions } : { filename, lineCount, positions };
    }
  }

  private async readScript(
    scriptPath: string,
  ): Promise<{ lineCount: number; debugId?: string; map?: { json: string; directory: string } } | undefined> {
    const info = await stat(scriptPath);
    if (!info.isFile() || info.size > this.maxScriptBytes) return undefined;
    const script = await readFile(scriptPath);
    let lineCount = 1;
    for (let index = script.indexOf(NEWLINE); index >= 0; index = script.indexOf(NEWLINE, index + 1)) lineCount++;
    const debugId = readDebugId(script);
    const map = await this.readMap(script, scriptPath);
    return {
      lineCount,
      ...(debugId === undefined ? {} : { debugId }),
      ...(map === undefined ? {} : { map }),
    };
  }

  private async readMap(
    script: Buffer,
    scriptPath: string,
  ): Promise<{ json: string; directory: string } | undefined> {
    const marker = script.lastIndexOf(MAPPING_URL_MARKER);
    if (marker < 4) return undefined;
    const prefix = script.toString('latin1', marker - 4, marker);
    if (prefix !== '//# ' && prefix !== '//@ ') return undefined;
    const valueStart = marker + MAPPING_URL_MARKER.length;
    const lineEnd = script.indexOf(NEWLINE, valueStart);
    const valueEnd = lineEnd < 0 ? script.length : lineEnd;
    const directory = path.dirname(scriptPath);

    const head = script.toString('latin1', valueStart, Math.min(valueEnd, valueStart + 128));
    const inline = DATA_URL.exec(head);
    if (inline) {
      const payloadLength = valueEnd - valueStart - inline[0].length;
      const base64 = inline[0].includes(';base64');
      if ((base64 ? payloadLength * 0.75 : payloadLength) > this.maxMapBytes) {
        throw new RangeError('inline source map over the size cap');
      }
      const payload = script.toString('latin1', valueStart + inline[0].length, valueEnd).trim();
      const json = base64 ? Buffer.from(payload, 'base64').toString('utf8') : decodeURIComponent(payload);
      return { json, directory };
    }

    const reference = script.toString('utf8', valueStart, valueEnd).trim();
    if (reference === '') return undefined;
    let mapPath: string;
    if (reference.startsWith('file://')) {
      mapPath = fileURLToPath(reference);
    } else if (URL_SCHEME.test(reference)) {
      return undefined;
    } else {
      mapPath = path.resolve(directory, decodeURIComponent(reference));
    }
    const mapInfo = await stat(mapPath);
    if (mapInfo.size > this.maxMapBytes) throw new RangeError('source map over the size cap');
    return { json: await readFile(mapPath, 'utf8'), directory: path.dirname(mapPath) };
  }
}
