/**
 * pprof `Profile` model and a hand-written protobuf encoder for it
 * (profile.proto). Only the fields the wire contract asks for are written.
 */

export interface PprofValueType {
  readonly type: string;
  readonly unit: string;
}

export interface PprofLabel {
  readonly key: string;
  readonly value: string;
}

export interface PprofSample {
  /** Leaf first. */
  readonly locationIds: readonly number[];
  readonly values: readonly number[];
  readonly labels: readonly PprofLabel[];
}

export interface PprofLine {
  readonly functionId: number;
  readonly line: number;
}

export interface PprofLocation {
  readonly id: number;
  /** 0: no mapping (a frame of the runtime). */
  readonly mappingId?: number;
  readonly lines: readonly PprofLine[];
}

/** A script the profile has frames of: its path and, when its source map has one, its debug id. */
export interface PprofMapping {
  readonly id: number;
  readonly filename: string;
  readonly buildId: string;
}

export interface PprofFunction {
  readonly id: number;
  readonly name: string;
  readonly filename: string;
  readonly startLine: number;
}

export interface PprofProfile {
  readonly sampleTypes: readonly PprofValueType[];
  readonly samples: readonly PprofSample[];
  readonly locations: readonly PprofLocation[];
  readonly functions: readonly PprofFunction[];
  readonly mappings?: readonly PprofMapping[];
  readonly timeNanos: bigint;
  readonly durationNanos: bigint;
  readonly periodType: PprofValueType;
  readonly period: number;
}

const WIRE_VARINT = 0;
const WIRE_LEN = 2;
const INITIAL_CAPACITY = 1024;
const TWO_POW_32 = 4294967296;

export class ProtoWriter {
  private buffer = new Uint8Array(INITIAL_CAPACITY);
  private length = 0;

  private reserve(extra: number): void {
    const needed = this.length + extra;
    if (needed <= this.buffer.length) return;
    let capacity = this.buffer.length * 2;
    while (capacity < needed) capacity *= 2;
    const grown = new Uint8Array(capacity);
    grown.set(this.buffer.subarray(0, this.length));
    this.buffer = grown;
  }

  /** Unsigned varint of a non-negative safe integer. */
  varint(value: number): void {
    if (!Number.isSafeInteger(value) || value < 0) {
      throw new RangeError(`varint out of range: ${value}`);
    }
    this.reserve(10);
    let low = value % TWO_POW_32;
    let high = (value - low) / TWO_POW_32;
    while (high > 0 || low > 0x7f) {
      this.buffer[this.length++] = (low & 0x7f) | 0x80;
      low = ((low >>> 7) | (high << 25)) >>> 0;
      high >>>= 7;
    }
    this.buffer[this.length++] = low;
  }

  /** Unsigned varint of a non-negative 64-bit integer. */
  varint64(value: bigint): void {
    if (value < 0n || value > 0xffffffffffffffffn) {
      throw new RangeError(`varint64 out of range: ${value}`);
    }
    this.reserve(10);
    let rest = value;
    while (rest > 0x7fn) {
      this.buffer[this.length++] = Number(rest & 0x7fn) | 0x80;
      rest >>= 7n;
    }
    this.buffer[this.length++] = Number(rest);
  }

  private tag(field: number, wireType: number): void {
    this.varint(field * 8 + wireType);
  }

  /** proto3: a zero scalar is left out. */
  uint(field: number, value: number): void {
    if (value === 0) return;
    this.tag(field, WIRE_VARINT);
    this.varint(value);
  }

  uint64(field: number, value: bigint): void {
    if (value === 0n) return;
    this.tag(field, WIRE_VARINT);
    this.varint64(value);
  }

  bytes(field: number, value: Uint8Array): void {
    this.tag(field, WIRE_LEN);
    this.varint(value.length);
    this.reserve(value.length);
    this.buffer.set(value, this.length);
    this.length += value.length;
  }

  packed(field: number, values: readonly number[]): void {
    if (values.length === 0) return;
    const inner = new ProtoWriter();
    for (const value of values) inner.varint(value);
    this.bytes(field, inner.view());
  }

  message(field: number, write: (inner: ProtoWriter) => void): void {
    const inner = new ProtoWriter();
    write(inner);
    this.bytes(field, inner.view());
  }

  /** A view over the internal buffer; valid until the next write. */
  view(): Uint8Array {
    return this.buffer.subarray(0, this.length);
  }

  finish(): Uint8Array {
    return this.buffer.slice(0, this.length);
  }
}

class StringTable {
  private readonly index = new Map<string, number>([['', 0]]);
  readonly entries: string[] = [''];

  id(value: string): number {
    const known = this.index.get(value);
    if (known !== undefined) return known;
    const id = this.entries.length;
    this.entries.push(value);
    this.index.set(value, id);
    return id;
  }
}

const PROFILE_SAMPLE_TYPE = 1;
const PROFILE_SAMPLE = 2;
const PROFILE_MAPPING = 3;
const PROFILE_LOCATION = 4;
const PROFILE_FUNCTION = 5;
const PROFILE_STRING_TABLE = 6;
const PROFILE_TIME_NANOS = 9;
const PROFILE_DURATION_NANOS = 10;
const PROFILE_PERIOD_TYPE = 11;
const PROFILE_PERIOD = 12;

export function encodeProfile(profile: PprofProfile): Uint8Array {
  const strings = new StringTable();
  const out = new ProtoWriter();
  const encoder = new TextEncoder();

  const valueType = (writer: ProtoWriter, value: PprofValueType): void => {
    writer.uint(1, strings.id(value.type));
    writer.uint(2, strings.id(value.unit));
  };

  for (const sampleType of profile.sampleTypes) {
    out.message(PROFILE_SAMPLE_TYPE, (writer) => valueType(writer, sampleType));
  }
  for (const sample of profile.samples) {
    out.message(PROFILE_SAMPLE, (writer) => {
      writer.packed(1, sample.locationIds);
      writer.packed(2, sample.values);
      for (const label of sample.labels) {
        writer.message(3, (labelWriter) => {
          labelWriter.uint(1, strings.id(label.key));
          labelWriter.uint(2, strings.id(label.value));
        });
      }
    });
  }
  for (const mapping of profile.mappings ?? []) {
    out.message(PROFILE_MAPPING, (writer) => {
      writer.uint(1, mapping.id);
      writer.uint(5, strings.id(mapping.filename));
      writer.uint(7, strings.id(mapping.buildId));
    });
  }
  for (const location of profile.locations) {
    out.message(PROFILE_LOCATION, (writer) => {
      writer.uint(1, location.id);
      writer.uint(2, location.mappingId ?? 0);
      for (const line of location.lines) {
        writer.message(4, (lineWriter) => {
          lineWriter.uint(1, line.functionId);
          lineWriter.uint(2, line.line);
        });
      }
    });
  }
  for (const fn of profile.functions) {
    out.message(PROFILE_FUNCTION, (writer) => {
      writer.uint(1, fn.id);
      writer.uint(2, strings.id(fn.name));
      writer.uint(4, strings.id(fn.filename));
      writer.uint(5, fn.startLine);
    });
  }
  const periodType = new ProtoWriter();
  valueType(periodType, profile.periodType);

  for (const entry of strings.entries) {
    out.bytes(PROFILE_STRING_TABLE, encoder.encode(entry));
  }
  out.uint64(PROFILE_TIME_NANOS, profile.timeNanos);
  out.uint64(PROFILE_DURATION_NANOS, profile.durationNanos);
  out.bytes(PROFILE_PERIOD_TYPE, periodType.view());
  out.uint(PROFILE_PERIOD, profile.period);
  return out.finish();
}
