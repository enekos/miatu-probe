/**
 * A small pprof reader for the tests: the inverse of `src/pprof.ts`, written
 * apart from it so the encoder is checked against an independent reading.
 */
import { gunzipSync } from 'node:zlib';

export interface DecodedFrame {
  readonly name: string;
  readonly filename: string;
  readonly startLine: number;
  readonly line: number;
}

export interface DecodedSample {
  /** Leaf first. */
  readonly frames: readonly DecodedFrame[];
  readonly values: readonly number[];
  readonly labels: Readonly<Record<string, string>>;
}

export interface DecodedProfile {
  readonly sampleTypes: ReadonlyArray<{ type: string; unit: string }>;
  readonly samples: readonly DecodedSample[];
  readonly periodType: { type: string; unit: string };
  readonly period: number;
  readonly timeNanos: bigint;
  readonly durationNanos: bigint;
  readonly locationCount: number;
  readonly functionCount: number;
  readonly mappings: ReadonlyArray<{ readonly filename: string; readonly buildId: string }>;
  /** The mapping filename of each sample's leaf location, '' when it has none. */
  readonly leafMappings: readonly string[];
}

class Reader {
  private offset = 0;
  constructor(private readonly bytes: Uint8Array) {}

  get done(): boolean {
    return this.offset >= this.bytes.length;
  }

  varint(): bigint {
    let value = 0n;
    let shift = 0n;
    for (;;) {
      const byte = this.bytes[this.offset++];
      if (byte === undefined) throw new Error('truncated varint');
      value |= BigInt(byte & 0x7f) << shift;
      if ((byte & 0x80) === 0) return value;
      shift += 7n;
    }
  }

  chunk(): Uint8Array {
    const length = Number(this.varint());
    const end = this.offset + length;
    if (end > this.bytes.length) throw new Error('truncated field');
    const chunk = this.bytes.subarray(this.offset, end);
    this.offset = end;
    return chunk;
  }
}

type Field = { field: number; value: bigint } | { field: number; bytes: Uint8Array };

function* fields(bytes: Uint8Array): Generator<Field> {
  const reader = new Reader(bytes);
  while (!reader.done) {
    const tag = Number(reader.varint());
    const field = tag >>> 3;
    const wireType = tag & 7;
    if (wireType === 0) yield { field, value: reader.varint() };
    else if (wireType === 2) yield { field, bytes: reader.chunk() };
    else throw new Error(`unexpected wire type ${wireType}`);
  }
}

function numbers(field: Field): number[] {
  if ('value' in field) return [Number(field.value)];
  const reader = new Reader(field.bytes);
  const out: number[] = [];
  while (!reader.done) out.push(Number(reader.varint()));
  return out;
}

interface RawMessage {
  readonly scalars: Map<number, bigint>;
  readonly repeated: Map<number, Field[]>;
}

function message(bytes: Uint8Array): RawMessage {
  const scalars = new Map<number, bigint>();
  const repeated = new Map<number, Field[]>();
  for (const field of fields(bytes)) {
    if ('value' in field) scalars.set(field.field, field.value);
    const list = repeated.get(field.field) ?? [];
    list.push(field);
    repeated.set(field.field, list);
  }
  return { scalars, repeated };
}

function submessages(raw: RawMessage, field: number): RawMessage[] {
  return (raw.repeated.get(field) ?? []).flatMap((entry) => ('bytes' in entry ? [message(entry.bytes)] : []));
}

function scalar(raw: RawMessage, field: number): number {
  return Number(raw.scalars.get(field) ?? 0n);
}

export function decodeProfile(bytes: Uint8Array): DecodedProfile {
  const root = message(bytes);
  const decoder = new TextDecoder();
  const strings = (root.repeated.get(6) ?? []).map((entry) => ('bytes' in entry ? decoder.decode(entry.bytes) : ''));
  const string = (index: number): string => {
    const value = strings[index];
    if (value === undefined) throw new Error(`string ${index} is not in the table`);
    return value;
  };
  const valueType = (raw: RawMessage): { type: string; unit: string } => ({
    type: string(scalar(raw, 1)),
    unit: string(scalar(raw, 2)),
  });

  const functions = new Map(
    submessages(root, 5).map((raw) => [
      scalar(raw, 1),
      { name: string(scalar(raw, 2)), filename: string(scalar(raw, 4)), startLine: scalar(raw, 5) },
    ]),
  );
  const locations = new Map(
    submessages(root, 4).map((raw) => {
      const lines = submessages(raw, 4);
      if (lines.length === 0) throw new Error('a location has no line');
      return [
        scalar(raw, 1),
        lines.map((line): DecodedFrame => {
          const fn = functions.get(scalar(line, 1));
          if (fn === undefined) throw new Error('a line points at no function');
          return { ...fn, line: scalar(line, 2) };
        }),
      ] as const;
    }),
  );

  const mappingRows = new Map(
    submessages(root, 3).map((raw) => [
      scalar(raw, 1),
      { filename: string(scalar(raw, 5)), buildId: string(scalar(raw, 7)) },
    ]),
  );
  const locationMapping = new Map(submessages(root, 4).map((raw) => [scalar(raw, 1), scalar(raw, 2)]));
  const leafMappings = submessages(root, 2).map((raw) => {
    const leaf = (raw.repeated.get(1) ?? []).flatMap(numbers)[0];
    const mapping = leaf === undefined ? undefined : mappingRows.get(locationMapping.get(leaf) ?? 0);
    return mapping?.filename ?? '';
  });
  const samples = submessages(root, 2).map((raw): DecodedSample => {
    const frames = (raw.repeated.get(1) ?? []).flatMap(numbers).flatMap((id) => {
      const location = locations.get(id);
      if (location === undefined) throw new Error(`location ${id} is not in the profile`);
      return location;
    });
    const labels: Record<string, string> = {};
    for (const label of submessages(raw, 3)) labels[string(scalar(label, 1))] = string(scalar(label, 2));
    return { frames, values: (raw.repeated.get(2) ?? []).flatMap(numbers), labels };
  });

  const periodType = submessages(root, 11)[0];
  if (periodType === undefined) throw new Error('no period type');
  return {
    sampleTypes: submessages(root, 1).map(valueType),
    samples,
    periodType: valueType(periodType),
    period: scalar(root, 12),
    timeNanos: root.scalars.get(9) ?? 0n,
    durationNanos: root.scalars.get(10) ?? 0n,
    locationCount: locations.size,
    functionCount: functions.size,
    mappings: [...mappingRows.values()],
    leafMappings,
  };
}

export function decodeGzippedProfile(body: Uint8Array): DecodedProfile {
  return decodeProfile(gunzipSync(body));
}

/** Share of the last sample value spent in stacks that contain `name`. */
export function inclusiveShare(profiles: readonly DecodedProfile[], name: string): number {
  let total = 0;
  let inside = 0;
  for (const profile of profiles) {
    for (const sample of profile.samples) {
      const value = sample.values.at(-1) ?? 0;
      total += value;
      if (sample.frames.some((frame) => frame.name === name)) inside += value;
    }
  }
  return total === 0 ? 0 : inside / total;
}
