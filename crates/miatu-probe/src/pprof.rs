//! pprof `Profile` (profile.proto): the model, how a window of stacks becomes
//! one, and a protobuf encoder for exactly the fields the wire contract uses.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::stackmap::Image;
use crate::symbolize::Frame;

/// Stacks sampled between `start` and `start + duration`.
#[derive(Debug)]
pub(crate) struct Window {
    pub(crate) start: SystemTime,
    pub(crate) duration: Duration,
    /// Nanoseconds of CPU one sample stands for, as measured for this window.
    pub(crate) period_nanos: u64,
    /// `cpu` or `wall` profile.
    pub(crate) clock: crate::sampler::Clock,
    pub(crate) stacks: Vec<Stack>,
}

/// One distinct stack of a window and how often it was sampled.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Stack {
    /// Leaf first: the interrupted program counter, then return addresses.
    pub(crate) frames: Box<[usize]>,
    /// The request label's id ([`crate::labels`]); 0 for none.
    pub(crate) operation: u64,
    pub(crate) count: u64,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Profile {
    pub(crate) strings: Vec<String>,
    pub(crate) sample_types: Vec<ValueType>,
    pub(crate) samples: Vec<Sample>,
    pub(crate) mappings: Vec<Mapping>,
    pub(crate) locations: Vec<Location>,
    pub(crate) functions: Vec<Function>,
    pub(crate) time_nanos: i64,
    pub(crate) duration_nanos: i64,
    pub(crate) period_type: ValueType,
    pub(crate) period: i64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ValueType {
    pub(crate) kind: i64,
    pub(crate) unit: i64,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Sample {
    pub(crate) location_ids: Vec<u64>,
    pub(crate) values: Vec<i64>,
    /// (key, value) string-table indices.
    pub(crate) labels: Vec<(i64, i64)>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Mapping {
    pub(crate) id: u64,
    pub(crate) memory_start: u64,
    pub(crate) memory_limit: u64,
    pub(crate) file_offset: u64,
    pub(crate) filename: i64,
    pub(crate) build_id: i64,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Location {
    pub(crate) id: u64,
    pub(crate) mapping_id: u64,
    pub(crate) address: u64,
    /// Innermost (inlined) first.
    pub(crate) lines: Vec<Line>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Line {
    pub(crate) function_id: u64,
    pub(crate) line: i64,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Function {
    pub(crate) id: u64,
    pub(crate) name: i64,
    pub(crate) system_name: i64,
    pub(crate) filename: i64,
}

/// The address to symbolise for frame `index` of a stack. A return address
/// points after the call, possibly into the next line or function, so callers
/// are looked up one byte earlier; the leaf is exact.
pub(crate) fn lookup_address(frame: usize, index: usize) -> usize {
    if index == 0 {
        frame
    } else {
        frame.saturating_sub(1)
    }
}

struct Interner {
    strings: Vec<String>,
    index: HashMap<String, i64>,
}

impl Interner {
    fn new() -> Self {
        Self {
            strings: vec![String::new()],
            index: HashMap::from([(String::new(), 0)]),
        }
    }

    fn intern(&mut self, value: &str) -> i64 {
        if let Some(index) = self.index.get(value) {
            return *index;
        }
        let index = i64::try_from(self.strings.len()).unwrap_or(0);
        self.strings.push(value.to_owned());
        self.index.insert(value.to_owned(), index);
        index
    }
}

/// Builds the CPU profile of one window. `symbols` maps a lookup address to
/// its frames, innermost first; an empty slice is "could not be symbolised".
pub(crate) fn build(
    window: &Window,
    mut symbols: impl FnMut(usize) -> Arc<[Frame]>,
    images: &[Image],
    executable: &str,
) -> Profile {
    let mut strings = Interner::new();
    let kind = match window.clock {
        crate::sampler::Clock::Cpu => "cpu",
        crate::sampler::Clock::Wall => "wall",
    };
    let mut profile = Profile {
        sample_types: vec![
            ValueType {
                kind: strings.intern("samples"),
                unit: strings.intern("count"),
            },
            ValueType {
                kind: strings.intern(kind),
                unit: strings.intern("nanoseconds"),
            },
        ],
        period_type: ValueType {
            kind: strings.intern(kind),
            unit: strings.intern("nanoseconds"),
        },
        period: to_i64(window.period_nanos),
        time_nanos: window
            .start
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| to_i64(since.as_nanos())),
        duration_nanos: to_i64(window.duration.as_nanos()),
        ..Profile::default()
    };

    let mut location_ids: HashMap<usize, u64> = HashMap::new();
    let mut function_ids: HashMap<(i64, i64), u64> = HashMap::new();
    let mut mapping_ids: HashMap<usize, u64> = HashMap::new();
    let mut catch_all: Option<u64> = None;

    let operation_key = strings.intern("operation");
    let mut operation_names: HashMap<u64, Option<i64>> = HashMap::new();
    for Stack {
        frames: stack,
        operation,
        count,
    } in &window.stacks
    {
        let mut ids = Vec::with_capacity(stack.len());
        for (index, frame) in stack.iter().enumerate() {
            let address = lookup_address(*frame, index);
            if let Some(id) = location_ids.get(&address) {
                ids.push(*id);
                continue;
            }
            let frames = symbols(address);
            let lines = frames
                .iter()
                .map(|frame| {
                    let name = strings.intern(&frame.name);
                    let filename = strings.intern(frame.file.as_deref().unwrap_or(""));
                    let next = to_u64(profile.functions.len()) + 1;
                    let function_id = *function_ids.entry((name, filename)).or_insert_with(|| {
                        profile.functions.push(Function {
                            id: next,
                            name,
                            system_name: name,
                            filename,
                        });
                        next
                    });
                    Line {
                        function_id,
                        line: i64::from(frame.line),
                    }
                })
                .collect::<Vec<_>>();

            let image = images
                .iter()
                .position(|image| image.start <= address && address < image.end);
            let mapping_id = match image.and_then(|index| Some((index, images.get(index)?))) {
                Some((index, image)) => {
                    let next = to_u64(profile.mappings.len()) + 1;
                    *mapping_ids.entry(index).or_insert_with(|| {
                        profile.mappings.push(Mapping {
                            id: next,
                            memory_start: to_u64(image.start),
                            memory_limit: to_u64(image.end),
                            file_offset: image.offset,
                            filename: strings.intern(&image.path),
                            build_id: strings.intern(&image.build_id),
                        });
                        next
                    })
                }
                // Outside every known image (vdso, JIT, an image mapped
                // since the snapshot): the executable's catch-all mapping.
                None => {
                    let next = to_u64(profile.mappings.len()) + 1;
                    *catch_all.get_or_insert_with(|| {
                        profile.mappings.push(Mapping {
                            id: next,
                            memory_start: 0,
                            memory_limit: u64::MAX,
                            file_offset: 0,
                            filename: strings.intern(executable),
                            build_id: 0,
                        });
                        next
                    })
                }
            };

            let id = to_u64(profile.locations.len()) + 1;
            profile.locations.push(Location {
                id,
                mapping_id,
                address: to_u64(address),
                lines,
            });
            location_ids.insert(address, id);
            ids.push(id);
        }
        let count = to_i64(*count);
        let label = *operation_names
            .entry(*operation)
            .or_insert_with(|| crate::labels::name(*operation).map(|name| strings.intern(&name)));
        profile.samples.push(Sample {
            location_ids: ids,
            values: vec![count, count.saturating_mul(profile.period)],
            labels: label
                .map(|value| vec![(operation_key, value)])
                .unwrap_or_default(),
        });
    }

    profile.strings = strings.strings;
    profile
}

fn to_i64(value: impl TryInto<i64>) -> i64 {
    value.try_into().unwrap_or(i64::MAX)
}

fn to_u64(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

const VARINT: u8 = 0;
const LENGTH_DELIMITED: u8 = 2;

#[derive(Default)]
struct Encoder {
    out: Vec<u8>,
}

impl Encoder {
    fn varint(&mut self, mut value: u64) {
        while value >= 0x80 {
            self.out.push((value & 0x7f) as u8 | 0x80);
            value >>= 7;
        }
        self.out.push(value as u8);
    }

    fn tag(&mut self, field: u32, wire: u8) {
        self.varint(u64::from(field) << 3 | u64::from(wire));
    }

    /// proto3: a zero scalar is left out.
    fn uint(&mut self, field: u32, value: u64) {
        if value != 0 {
            self.tag(field, VARINT);
            self.varint(value);
        }
    }

    fn int(&mut self, field: u32, value: i64) {
        self.uint(field, value.cast_unsigned());
    }

    fn bytes(&mut self, field: u32, value: &[u8]) {
        self.tag(field, LENGTH_DELIMITED);
        self.varint(to_u64(value.len()));
        self.out.extend_from_slice(value);
    }

    fn message(&mut self, field: u32, fill: impl FnOnce(&mut Encoder)) {
        let mut inner = Encoder::default();
        fill(&mut inner);
        self.bytes(field, &inner.out);
    }

    fn packed(&mut self, field: u32, values: impl Iterator<Item = u64>) {
        let mut inner = Encoder::default();
        for value in values {
            inner.varint(value);
        }
        if !inner.out.is_empty() {
            self.bytes(field, &inner.out);
        }
    }

    fn value_type(&mut self, field: u32, value: ValueType) {
        self.message(field, |m| {
            m.int(1, value.kind);
            m.int(2, value.unit);
        });
    }
}

impl Profile {
    /// Serialises the profile as an uncompressed protobuf message.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut e = Encoder::default();
        for sample_type in &self.sample_types {
            e.value_type(1, *sample_type);
        }
        for sample in &self.samples {
            e.message(2, |m| {
                m.packed(1, sample.location_ids.iter().copied());
                m.packed(2, sample.values.iter().map(|v| v.cast_unsigned()));
                for (key, value) in &sample.labels {
                    m.message(3, |l| {
                        l.int(1, *key);
                        l.int(2, *value);
                    });
                }
            });
        }
        for mapping in &self.mappings {
            e.message(3, |m| {
                m.uint(1, mapping.id);
                m.uint(2, mapping.memory_start);
                m.uint(3, mapping.memory_limit);
                m.uint(4, mapping.file_offset);
                m.int(5, mapping.filename);
                m.int(7, mapping.build_id);
            });
        }
        for location in &self.locations {
            e.message(4, |m| {
                m.uint(1, location.id);
                m.uint(2, location.mapping_id);
                m.uint(3, location.address);
                for line in &location.lines {
                    m.message(4, |l| {
                        l.uint(1, line.function_id);
                        l.int(2, line.line);
                    });
                }
            });
        }
        for function in &self.functions {
            e.message(5, |m| {
                m.uint(1, function.id);
                m.int(2, function.name);
                m.int(3, function.system_name);
                m.int(4, function.filename);
            });
        }
        for string in &self.strings {
            e.bytes(6, string.as_bytes());
        }
        e.int(9, self.time_nanos);
        e.int(10, self.duration_nanos);
        e.value_type(11, self.period_type);
        e.int(12, self.period);
        e.out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varints_and_tags() {
        let mut e = Encoder::default();
        e.uint(1, 150);
        e.int(2, -1);
        e.uint(3, 0);
        e.bytes(4, b"hi");
        e.packed(5, [1u64, 300].into_iter());
        assert_eq!(
            e.out,
            [
                0x08, 0x96, 0x01, // field 1 = 150
                0x10, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
                0x01, // field 2 = -1
                0x22, 0x02, b'h', b'i', // field 4
                0x2a, 0x03, 0x01, 0xac, 0x02, // field 5 packed
            ]
        );
    }

    fn stack(frames: &[usize], operation: u64, count: u64) -> Stack {
        Stack {
            frames: frames.into(),
            operation,
            count,
        }
    }

    #[test]
    fn a_labelled_stack_carries_its_operation() {
        let id = crate::labels::intern("pprof-test GET /jobs");
        let window = Window {
            start: SystemTime::UNIX_EPOCH,
            duration: Duration::from_secs(1),
            period_nanos: 1,
            clock: crate::sampler::Clock::Cpu,
            stacks: vec![stack(&[0x5000], id, 2), stack(&[0x5000], 0, 1)],
        };
        let profile = build(&window, |_| Vec::new().into(), &[], "/bin/app");
        let text = |index: i64| profile.strings[usize::try_from(index).unwrap()].as_str();
        let labels: Vec<Vec<(&str, &str)>> = profile
            .samples
            .iter()
            .map(|s| s.labels.iter().map(|(k, v)| (text(*k), text(*v))).collect())
            .collect();
        assert_eq!(
            labels,
            vec![vec![("operation", "pprof-test GET /jobs")], vec![]]
        );
        assert!(String::from_utf8_lossy(&profile.encode()).contains("pprof-test GET /jobs"));
    }

    fn frame(name: &str, file: Option<&str>, line: u32) -> Frame {
        Frame {
            name: name.to_owned(),
            file: file.map(str::to_owned),
            line,
        }
    }

    #[test]
    fn builds_locations_functions_and_mappings() {
        let window = Window {
            start: SystemTime::UNIX_EPOCH + Duration::from_secs(5),
            duration: Duration::from_secs(2),
            period_nanos: 10_000_000,
            clock: crate::sampler::Clock::Cpu,
            stacks: vec![
                stack(&[0x1000, 0x2001, 0x9001], 0, 3),
                stack(&[0x2000, 0x9001], 0, 1),
            ],
        };
        let images = [Image {
            start: 0x9000,
            end: 0xa000,
            offset: 0x40,
            path: "/lib/libx.so".to_owned(),
            build_id: "abc123".to_owned(),
        }];
        let profile = build(
            &window,
            |address| match address {
                0x1000 => vec![
                    frame("inner", Some("a.rs"), 7),
                    frame("outer", Some("a.rs"), 20),
                ]
                .into(),
                0x2000 => vec![frame("outer", Some("a.rs"), 21)].into(),
                _ => Vec::new().into(),
            },
            &images,
            "/bin/app",
        );

        assert_eq!(profile.time_nanos, 5_000_000_000);
        assert_eq!(profile.duration_nanos, 2_000_000_000);
        assert_eq!(profile.period, 10_000_000);
        let text = |index: i64| profile.strings[usize::try_from(index).unwrap()].as_str();
        assert_eq!(text(profile.sample_types[1].kind), "cpu");
        assert_eq!(text(profile.sample_types[1].unit), "nanoseconds");
        assert_eq!(profile.strings[0], "");

        // 0x2001 is a return address: it shares the location of leaf 0x2000.
        assert_eq!(profile.samples[0].location_ids, [1, 2, 3]);
        assert_eq!(profile.samples[0].values, [3, 30_000_000]);
        assert_eq!(profile.samples[1].location_ids, [2, 3]);
        assert_eq!(profile.functions.len(), 2);
        assert_eq!(profile.locations[0].lines.len(), 2);
        assert_eq!(profile.locations[0].lines[0].line, 7);
        assert_eq!(
            profile.locations[0].mapping_id, 1,
            "outside every image: catch-all"
        );
        assert_eq!(text(profile.mappings[0].filename), "/bin/app");
        assert_eq!(
            profile.locations[1].lines[0].function_id,
            profile.locations[0].lines[1].function_id
        );

        let unresolved = &profile.locations[2];
        assert_eq!(unresolved.address, 0x9000);
        assert!(unresolved.lines.is_empty());
        assert_eq!(unresolved.mapping_id, 2);
        assert_eq!(profile.mappings[1].memory_start, 0x9000);
        assert_eq!(text(profile.mappings[1].filename), "/lib/libx.so");
        assert_eq!(text(profile.mappings[1].build_id), "abc123");
    }

    #[test]
    fn unresolved_address_outside_every_image_gets_the_catch_all_mapping() {
        let window = Window {
            start: SystemTime::UNIX_EPOCH,
            duration: Duration::from_secs(1),
            period_nanos: 1,
            clock: crate::sampler::Clock::Cpu,
            stacks: vec![stack(&[0x5000, 0x6000], 0, 1)],
        };
        let profile = build(&window, |_| Vec::new().into(), &[], "/bin/app");
        assert_eq!(profile.mappings.len(), 1);
        assert!(
            profile
                .locations
                .iter()
                .all(|l| l.mapping_id == 1 && l.lines.is_empty())
        );
    }
}
