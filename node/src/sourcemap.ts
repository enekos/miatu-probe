/**
 * A minimal source-map (v3) consumer: enough to turn a generated
 * (line, column) into the original source and line.
 */

const FIELDS_PER_SEGMENT = 4;
const VLQ_CONTINUATION = 32;
const VLQ_INVALID = 255;

const BASE64_VALUES = new Uint8Array(128).fill(VLQ_INVALID);
{
  const alphabet = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
  for (let index = 0; index < alphabet.length; index++) {
    BASE64_VALUES[alphabet.charCodeAt(index)] = index;
  }
}

const COMMA = 44;
const SEMICOLON = 59;

export interface OriginalPosition {
  /** Entry of `sources` exactly as the map spells it. */
  readonly source: string;
  /** 1-based. */
  readonly line: number;
}

export class SourceMapError extends Error {
  override readonly name = 'SourceMapError';
}

export class SourceMap {
  private constructor(
    readonly sourceRoot: string,
    /** The map's `debugId` (ECMA-426 proposal), when the bundler wrote one. */
    readonly debugId: string | undefined,
    private readonly sources: ReadonlyArray<string | null>,
    /** `[generatedLine, generatedColumn, sourceIndex, originalLine]` per segment, all 0-based, in generated order. */
    private readonly segments: Int32Array,
  ) {}

  static parse(json: string): SourceMap {
    let raw: unknown;
    try {
      raw = JSON.parse(json);
    } catch (cause) {
      throw new SourceMapError('source map is not JSON', { cause });
    }
    if (typeof raw !== 'object' || raw === null) throw new SourceMapError('source map is not an object');
    const map = raw as Record<string, unknown>;
    if (map['version'] !== 3) throw new SourceMapError('unsupported source map version');
    if ('sections' in map) throw new SourceMapError('indexed source maps are not supported');
    const { sources, mappings, sourceRoot } = map;
    if (!Array.isArray(sources) || typeof mappings !== 'string') {
      throw new SourceMapError('source map lacks sources or mappings');
    }
    const cleanSources = sources.map((source: unknown) => (typeof source === 'string' ? source : null));
    const debugId = map['debugId'] ?? map['debug_id'];
    return new SourceMap(
      typeof sourceRoot === 'string' ? sourceRoot : '',
      typeof debugId === 'string' && debugId.length <= 64 ? debugId.toLowerCase() : undefined,
      cleanSources,
      decodeMappings(mappings, cleanSources.length),
    );
  }

  get segmentCount(): number {
    return this.segments.length / FIELDS_PER_SEGMENT;
  }

  get byteSize(): number {
    return this.segments.byteLength;
  }

  /**
   * The mapping that covers a generated position: the last segment on that
   * line starting at or before `column`, else the first one on the line.
   * Without a column, the first segment on the line.
   */
  originalPositionFor(line: number, column?: number): OriginalPosition | undefined {
    const first = this.lowerBound(line, 0);
    if (first >= this.segmentCount || this.segments[first * FIELDS_PER_SEGMENT] !== line) return undefined;
    let chosen = first;
    if (column !== undefined) {
      const after = this.lowerBound(line, column + 1);
      if (after > first) chosen = after - 1;
    }
    const offset = chosen * FIELDS_PER_SEGMENT;
    const source = this.sources[this.segments[offset + 2] ?? -1];
    if (source === undefined || source === null) return undefined;
    return { source, line: (this.segments[offset + 3] ?? 0) + 1 };
  }

  /** Index of the first segment at or after (line, column). */
  private lowerBound(line: number, column: number): number {
    let low = 0;
    let high = this.segmentCount;
    while (low < high) {
      const middle = (low + high) >>> 1;
      const offset = middle * FIELDS_PER_SEGMENT;
      const segmentLine = this.segments[offset] ?? 0;
      const before = segmentLine < line || (segmentLine === line && (this.segments[offset + 1] ?? 0) < column);
      if (before) low = middle + 1;
      else high = middle;
    }
    return low;
  }
}

function decodeMappings(mappings: string, sourceCount: number): Int32Array {
  const end = mappings.length;
  let upperBound = 1;
  for (let index = 0; index < end; index++) {
    const code = mappings.charCodeAt(index);
    if (code === COMMA || code === SEMICOLON) upperBound++;
  }
  const out = new Int32Array(upperBound * FIELDS_PER_SEGMENT);
  let length = 0;
  let generatedLine = 0;
  let generatedColumn = 0;
  let sourceIndex = 0;
  let originalLine = 0;
  let lineStart = 0;
  let lineSorted = true;
  const fields = [0, 0, 0, 0, 0];
  let position = 0;

  const sortLine = (): void => {
    if (lineSorted) return;
    const rows: Int32Array[] = [];
    for (let offset = lineStart; offset < length; offset += FIELDS_PER_SEGMENT) {
      rows.push(out.slice(offset, offset + FIELDS_PER_SEGMENT));
    }
    rows.sort((a, b) => (a[1] ?? 0) - (b[1] ?? 0));
    rows.forEach((row, index) => out.set(row, lineStart + index * FIELDS_PER_SEGMENT));
  };

  while (position < end) {
    const code = mappings.charCodeAt(position);
    if (code === SEMICOLON) {
      sortLine();
      generatedLine++;
      generatedColumn = 0;
      lineStart = length;
      lineSorted = true;
      position++;
      continue;
    }
    if (code === COMMA) {
      position++;
      continue;
    }
    let fieldCount = 0;
    while (position < end) {
      const first = mappings.charCodeAt(position);
      if (first === COMMA || first === SEMICOLON) break;
      let value = 0;
      let shift = 0;
      let digit: number;
      do {
        if (position >= end) throw new SourceMapError('truncated VLQ');
        const char = mappings.charCodeAt(position++);
        digit = char < 128 ? (BASE64_VALUES[char] ?? VLQ_INVALID) : VLQ_INVALID;
        if (digit === VLQ_INVALID) throw new SourceMapError('invalid VLQ character');
        value += (digit & 31) * 2 ** shift;
        shift += 5;
        if (shift > 35) throw new SourceMapError('VLQ value too large');
      } while (digit & VLQ_CONTINUATION);
      const negative = value % 2 === 1;
      const magnitude = Math.floor(value / 2);
      if (fieldCount < fields.length) fields[fieldCount] = negative ? -magnitude : magnitude;
      fieldCount++;
    }
    const previousColumn = generatedColumn;
    generatedColumn += fields[0] ?? 0;
    if (fieldCount < 4) continue;
    sourceIndex += fields[1] ?? 0;
    originalLine += fields[2] ?? 0;
    if (sourceIndex < 0 || sourceIndex >= sourceCount || originalLine < 0 || generatedColumn < 0) {
      throw new SourceMapError('mapping points outside the map');
    }
    if (generatedColumn < previousColumn && length > lineStart) lineSorted = false;
    out[length++] = generatedLine;
    out[length++] = generatedColumn;
    out[length++] = sourceIndex;
    out[length++] = originalLine;
  }
  sortLine();
  return out.slice(0, length);
}
