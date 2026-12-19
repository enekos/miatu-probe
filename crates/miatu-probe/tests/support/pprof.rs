//! A decoder for the subset of pprof `Profile` the probe writes. It is the
//! inverse of the crate's encoder, written separately so that a mistake in
//! one does not hide in the other.

use std::collections::HashMap;
use std::io::Read;

#[derive(Debug, Default)]
pub struct Profile {
    pub sample_types: Vec<(String, String)>,
    pub samples: Vec<Sample>,
    pub mappings: Vec<Mapping>,
    pub locations: HashMap<u64, Location>,
    pub functions: HashMap<u64, Function>,
    pub strings: Vec<String>,
    pub time_nanos: i64,
    pub duration_nanos: i64,
    pub period_type: (String, String),
    pub period: i64,
}

#[derive(Debug, Default)]
pub struct Sample {
    pub location_ids: Vec<u64>,
    pub values: Vec<i64>,
    /// String labels, (key, value).
    pub labels: Vec<(String, String)>,
    raw_labels: Vec<(u64, u64)>,
}

#[derive(Debug, Default)]
pub struct Mapping {
    pub id: u64,
    pub memory_start: u64,
    pub memory_limit: u64,
    pub filename: String,
    pub build_id: String,
}

#[derive(Debug, Default)]
pub struct Location {
    pub mapping_id: u64,
    pub address: u64,
    /// (function id, line), innermost first.
    pub lines: Vec<(u64, i64)>,
}

#[derive(Debug, Default, Clone)]
pub struct Function {
    pub name: String,
    pub filename: String,
}

/// One resolved frame of a sample.
#[derive(Debug, Clone)]
pub struct Frame {
    pub name: String,
    pub filename: String,
    pub line: i64,
}

enum Value<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
}

struct Reader<'a> {
    data: &'a [u8],
}

impl<'a> Reader<'a> {
    fn varint(&mut self) -> u64 {
        let mut value = 0u64;
        let mut shift = 0;
        loop {
            let (byte, rest) = self.data.split_first().expect("truncated varint");
            self.data = rest;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return value;
            }
            shift += 7;
            assert!(shift < 70, "varint too long");
        }
    }

    fn field(&mut self) -> Option<(u64, Value<'a>)> {
        if self.data.is_empty() {
            return None;
        }
        let key = self.varint();
        let value = match key & 7 {
            0 => Value::Varint(self.varint()),
            2 => {
                let len = usize::try_from(self.varint()).unwrap();
                let (bytes, rest) = self.data.split_at(len);
                self.data = rest;
                Value::Bytes(bytes)
            }
            other => panic!("unexpected wire type {other}"),
        };
        Some((key >> 3, value))
    }
}

fn fields(data: &[u8]) -> Vec<(u64, Value<'_>)> {
    let mut reader = Reader { data };
    std::iter::from_fn(|| reader.field()).collect()
}

fn packed(value: &Value<'_>) -> Vec<u64> {
    match value {
        Value::Varint(v) => vec![*v],
        Value::Bytes(bytes) => {
            let mut reader = Reader { data: bytes };
            let mut out = Vec::new();
            while !reader.data.is_empty() {
                out.push(reader.varint());
            }
            out
        }
    }
}

fn scalar(value: &Value<'_>) -> u64 {
    match value {
        Value::Varint(v) => *v,
        Value::Bytes(_) => panic!("expected a varint"),
    }
}

fn bytes<'a>(value: &Value<'a>) -> &'a [u8] {
    match value {
        Value::Bytes(bytes) => bytes,
        Value::Varint(_) => panic!("expected bytes"),
    }
}

pub fn gunzip(data: &[u8]) -> Vec<u8> {
    assert_eq!(&data[..2], [0x1f, 0x8b], "gzip magic");
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(data)
        .read_to_end(&mut out)
        .expect("valid gzip");
    out
}

pub fn decode_gzipped(data: &[u8]) -> Profile {
    decode(&gunzip(data))
}

pub fn decode(data: &[u8]) -> Profile {
    let mut profile = Profile::default();
    let mut sample_types = Vec::new();
    let mut period_type = (0u64, 0u64);
    let mut functions = Vec::new();
    let mut mappings = Vec::new();
    let pair = |data: &[u8]| {
        let mut out = (0, 0);
        for (number, value) in fields(data) {
            match number {
                1 => out.0 = scalar(&value),
                2 => out.1 = scalar(&value),
                _ => {}
            }
        }
        out
    };

    for (number, value) in fields(data) {
        match number {
            1 => sample_types.push(pair(bytes(&value))),
            2 => {
                let mut sample = Sample::default();
                for (number, value) in fields(bytes(&value)) {
                    match number {
                        1 => sample.location_ids.extend(packed(&value)),
                        2 => sample
                            .values
                            .extend(packed(&value).iter().map(|v| *v as i64)),
                        3 => sample.raw_labels.push(pair(bytes(&value))),
                        _ => {}
                    }
                }
                profile.samples.push(sample);
            }
            3 => {
                let mut mapping = (Mapping::default(), 0u64, 0u64);
                for (number, value) in fields(bytes(&value)) {
                    match number {
                        1 => mapping.0.id = scalar(&value),
                        2 => mapping.0.memory_start = scalar(&value),
                        3 => mapping.0.memory_limit = scalar(&value),
                        5 => mapping.1 = scalar(&value),
                        7 => mapping.2 = scalar(&value),
                        _ => {}
                    }
                }
                mappings.push(mapping);
            }
            4 => {
                let mut id = 0;
                let mut location = Location::default();
                for (number, value) in fields(bytes(&value)) {
                    match number {
                        1 => id = scalar(&value),
                        2 => location.mapping_id = scalar(&value),
                        3 => location.address = scalar(&value),
                        4 => {
                            let (function, line) = pair(bytes(&value));
                            location.lines.push((function, line as i64));
                        }
                        _ => {}
                    }
                }
                assert!(id != 0, "location without id");
                assert!(
                    profile.locations.insert(id, location).is_none(),
                    "duplicate location {id}"
                );
            }
            5 => {
                let mut function = (0u64, 0u64, 0u64);
                for (number, value) in fields(bytes(&value)) {
                    match number {
                        1 => function.0 = scalar(&value),
                        2 => function.1 = scalar(&value),
                        4 => function.2 = scalar(&value),
                        _ => {}
                    }
                }
                functions.push(function);
            }
            6 => profile
                .strings
                .push(String::from_utf8(bytes(&value).to_vec()).expect("utf-8 string table")),
            9 => profile.time_nanos = scalar(&value) as i64,
            10 => profile.duration_nanos = scalar(&value) as i64,
            11 => period_type = pair(bytes(&value)),
            12 => profile.period = scalar(&value) as i64,
            other => panic!("field {other} is not one the probe writes"),
        }
    }

    let text = |index: u64| profile.strings[usize::try_from(index).unwrap()].clone();
    profile.sample_types = sample_types
        .iter()
        .map(|(k, u)| (text(*k), text(*u)))
        .collect();
    profile.period_type = (text(period_type.0), text(period_type.1));
    for (id, name, filename) in functions {
        let function = Function {
            name: text(name),
            filename: text(filename),
        };
        assert!(
            profile.functions.insert(id, function).is_none(),
            "duplicate function {id}"
        );
    }
    for (mut mapping, filename, build_id) in mappings {
        mapping.filename = text(filename);
        mapping.build_id = text(build_id);
        profile.mappings.push(mapping);
    }
    let labels: Vec<Vec<(String, String)>> = profile
        .samples
        .iter()
        .map(|s| {
            s.raw_labels
                .iter()
                .map(|(k, v)| (text(*k), text(*v)))
                .collect()
        })
        .collect();
    for (sample, labels) in profile.samples.iter_mut().zip(labels) {
        sample.labels = labels;
    }
    profile
}

impl Profile {
    /// The frames of `sample`, leaf first, inlined frames expanded.
    pub fn frames(&self, sample: &Sample) -> Vec<Frame> {
        let mut frames = Vec::new();
        for id in &sample.location_ids {
            let location = self
                .locations
                .get(id)
                .expect("sample points at a known location");
            for (function, line) in &location.lines {
                let function = self
                    .functions
                    .get(function)
                    .expect("line points at a known function");
                frames.push(Frame {
                    name: function.name.clone(),
                    filename: function.filename.clone(),
                    line: *line,
                });
            }
        }
        frames
    }

    /// Sum of the stored value (the last one) over all samples.
    /// The value of every sample labelled `operation=name` (`""`: unlabelled).
    pub fn total_for_operation(&self, name: &str) -> i64 {
        self.samples
            .iter()
            .filter(|s| {
                let operation = s.labels.iter().find(|(k, _)| k == "operation");
                operation.map_or("", |(_, v)| v.as_str()) == name
            })
            .map(|s| s.values.last().copied().unwrap_or(0))
            .sum()
    }

    pub fn total(&self) -> i64 {
        self.samples.iter().filter_map(|s| s.values.last()).sum()
    }

    /// Sum of the stored value over samples with a frame whose function name
    /// ends with `suffix`.
    pub fn total_through(&self, suffix: &str) -> i64 {
        self.samples
            .iter()
            .filter(|sample| self.frames(sample).iter().any(|f| f.name.ends_with(suffix)))
            .filter_map(|s| s.values.last())
            .sum()
    }

    /// Every distinct frame whose function name ends with `suffix`.
    pub fn frames_named(&self, suffix: &str) -> Vec<Frame> {
        self.samples
            .iter()
            .flat_map(|sample| self.frames(sample))
            .filter(|frame| frame.name.ends_with(suffix))
            .collect()
    }
}
