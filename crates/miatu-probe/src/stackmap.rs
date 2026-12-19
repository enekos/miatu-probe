//! Linux: which address ranges may hold a thread stack, readable from the
//! signal handler, plus the executable images for the pprof mapping table.
//!
//! The handler cannot ask pthreads for the stack bounds (not async-signal-safe
//! on Linux), so the probe thread parses `/proc/self/maps` and publishes the
//! private read-write anonymous ranges into a fixed table of atomics. The
//! handler looks its interrupted stack pointer up in it. A range is an upper
//! bound, not a promise: the kernel merges a stack with anonymous memory next
//! to it, and the snapshot ages, so the handler also probes every page it is
//! about to read.
//!
//! The table is a seqlock. The single writer makes `SEQ` odd, stores the
//! ranges, and makes it even again. A reader that sees an odd value, or a
//! value that changed while it read, reports "unknown" and never retries, so a
//! handler that interrupts the writer cannot spin. Every access is `SeqCst`:
//! the reader's verdict depends on a single order of its loads relative to the
//! writer's stores across `SEQ` and the data, and the cost is a handful of
//! loads per sample.
#![cfg_attr(
    not(target_os = "linux"),
    allow(
        dead_code,
        reason = "only Linux uses the table; other targets compile it for its tests"
    )
)]

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

const CAPACITY: usize = 8192;

static SEQ: AtomicUsize = AtomicUsize::new(0);
static LEN: AtomicUsize = AtomicUsize::new(0);
static LOW: [AtomicUsize; CAPACITY] = [const { AtomicUsize::new(0) }; CAPACITY];
static HIGH: [AtomicUsize; CAPACITY] = [const { AtomicUsize::new(0) }; CAPACITY];
/// Serialises writers and keeps their scratch buffer.
static WRITER: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

/// An executable, file-backed mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Image {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) offset: u64,
    pub(crate) path: String,
    /// GNU build id or Mach-O UUID, lowercase hex; empty when unknown.
    pub(crate) build_id: String,
}

/// The range that contains `address`, if the last published snapshot has one.
/// Async-signal-safe: atomic loads only.
pub(crate) fn lookup(address: usize) -> Option<(usize, usize)> {
    let before = SEQ.load(Ordering::SeqCst);
    if before & 1 == 1 {
        return None;
    }
    let len = LEN.load(Ordering::SeqCst).min(CAPACITY);
    let mut low = 0;
    let mut high = len;
    while low < high {
        let middle = low + (high - low) / 2;
        if LOW.get(middle)?.load(Ordering::SeqCst) <= address {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    let index = low.checked_sub(1)?;
    let start = LOW.get(index)?.load(Ordering::SeqCst);
    let end = HIGH.get(index)?.load(Ordering::SeqCst);
    if SEQ.load(Ordering::SeqCst) != before {
        return None;
    }
    (start <= address && address < end).then_some((start, end))
}

/// Publishes `ranges`; returns how many did not fit.
pub(crate) fn publish(ranges: &[(usize, usize)]) -> usize {
    let mut sorted = WRITER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    sorted.clear();
    sorted.extend(ranges.iter().copied().filter(|(start, end)| start < end));
    sorted.sort_unstable();
    sorted.dedup_by(|next, kept| {
        if next.0 <= kept.1 {
            kept.1 = kept.1.max(next.1);
            true
        } else {
            false
        }
    });
    let kept = sorted.len().min(CAPACITY);

    SEQ.fetch_add(1, Ordering::SeqCst);
    for ((start, end), (low, high)) in sorted.iter().zip(LOW.iter().zip(HIGH.iter())) {
        low.store(*start, Ordering::SeqCst);
        high.store(*end, Ordering::SeqCst);
    }
    LEN.store(kept, Ordering::SeqCst);
    SEQ.fetch_add(1, Ordering::SeqCst);
    sorted.len() - kept
}

/// Stack candidates and executable images from the text of `/proc/self/maps`.
pub(crate) fn parse(maps: &str) -> (Vec<(usize, usize)>, Vec<Image>) {
    let mut stacks = Vec::new();
    let mut images = Vec::new();
    for line in maps.lines() {
        let mut fields = line.splitn(6, ' ');
        let (Some(range), Some(permissions), Some(offset)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let path = fields.nth(2).map_or("", str::trim);
        let Some((start, end)) = range.split_once('-') else {
            continue;
        };
        let (Ok(start), Ok(end)) = (
            usize::from_str_radix(start, 16),
            usize::from_str_radix(end, 16),
        ) else {
            continue;
        };
        let anonymous = path.is_empty() || path.starts_with("[stack") || path.starts_with("[anon");
        if permissions.starts_with("rw") && permissions.ends_with('p') && anonymous {
            stacks.push((start, end));
        }
        if permissions.contains('x') && path.starts_with('/') {
            images.push(Image {
                start,
                end,
                offset: u64::from_str_radix(offset, 16).unwrap_or(0),
                path: path.to_owned(),
                build_id: String::new(),
            });
        }
    }
    (stacks, images)
}

/// True when one of `images` is Apple's Rosetta translator, which maps itself
/// into every x86_64 process it runs in a Linux VM on Apple silicon.
pub(crate) fn has_rosetta(images: &[Image]) -> bool {
    images
        .iter()
        .any(|image| image.path.rsplit('/').next() == Some("rosetta"))
}

/// Re-reads `/proc/self/maps` and publishes the stack candidates. Returns how
/// many ranges did not fit, or `None` when the file could not be read.
#[cfg(target_os = "linux")]
pub(crate) fn refresh() -> Option<usize> {
    let maps = std::fs::read_to_string("/proc/self/maps").ok()?;
    let (stacks, _) = parse(&maps);
    Some(publish(&stacks))
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn refresh() -> Option<usize> {
    Some(0)
}

/// Executable images of this process, sorted by start address, without
/// build ids.
#[cfg(target_os = "linux")]
pub(crate) fn images() -> Vec<Image> {
    let Ok(maps) = std::fs::read_to_string("/proc/self/maps") else {
        return Vec::new();
    };
    let (_, mut images) = parse(&maps);
    images.sort_by_key(|image| image.start);
    images
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn images() -> Vec<Image> {
    Vec::new()
}

/// Executable images with their build ids, for the pprof mapping table.
#[cfg(target_os = "linux")]
pub(crate) fn images_with_build_ids() -> Vec<Image> {
    let modules = crate::buildid::modules();
    let mut images = images();
    for image in &mut images {
        if let Some(module) = modules.iter().find(|m| m.path == image.path) {
            image.build_id.clone_from(&module.build_id);
        }
    }
    images
}

/// macOS has no `/proc/self/maps`: dyld's image list gives each image's
/// text range and UUID.
#[cfg(not(target_os = "linux"))]
pub(crate) fn images_with_build_ids() -> Vec<Image> {
    let mut images: Vec<Image> = crate::buildid::modules()
        .into_iter()
        .filter(|module| module.start < module.end)
        .map(|module| Image {
            start: module.start,
            end: module.end,
            offset: 0,
            path: module.path,
            build_id: module.build_id,
        })
        .collect();
    images.sort_by_key(|image| image.start);
    images
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAPS: &str = "\
55d0c4a00000-55d0c4a2c000 r--p 00000000 fd:01 1234                       /usr/bin/app
55d0c4a2c000-55d0c4b8a000 r-xp 0002c000 fd:01 1234                       /usr/bin/app
55d0c4c00000-55d0c4c21000 rw-p 00000000 00:00 0                          [heap]
7f1a00000000-7f1a00021000 rw-p 00000000 00:00 0
7f1a10000000-7f1a10001000 ---p 00000000 00:00 0
7f1a10001000-7f1a10801000 rw-p 00000000 00:00 0
7f1a20000000-7f1a20200000 r-xp 00028000 fd:01 99                         /usr/lib/libc.so.6
7f1a20400000-7f1a20402000 rw-p 00214000 fd:01 99                         /usr/lib/libc.so.6
7ffc1e500000-7ffc1e521000 rw-p 00000000 00:00 0                          [stack]
7ffc1e5f0000-7ffc1e5f2000 r-xp 00000000 00:00 0                          [vdso]
garbage line
";

    #[test]
    fn parses_stack_candidates_and_images() {
        let (stacks, images) = parse(MAPS);
        assert_eq!(
            stacks,
            vec![
                (0x7f1a_0000_0000, 0x7f1a_0002_1000),
                (0x7f1a_1000_1000, 0x7f1a_1080_1000),
                (0x7ffc_1e50_0000, 0x7ffc_1e52_1000),
            ]
        );
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].path, "/usr/bin/app");
        assert_eq!(images[0].offset, 0x2c000);
        assert_eq!(images[1].start, 0x7f1a_2000_0000);
    }

    #[test]
    fn rosetta_is_recognised_by_its_mapping() {
        let (_, native) = parse(MAPS);
        assert!(!has_rosetta(&native));
        let translated = format!(
            "{MAPS}800000027000-80000009a000 r-xp 00027000 00:18 2                          /run/rosetta/rosetta\n"
        );
        let (_, images) = parse(&translated);
        assert!(has_rosetta(&images));
        let (_, lookalike) = parse("1000-2000 r-xp 00000000 00:18 2    /opt/rosetta/bin/app\n");
        assert!(!has_rosetta(&lookalike));
    }

    #[test]
    fn lookup_finds_the_containing_range_only() {
        let dropped = publish(&[(300, 400), (100, 200), (200, 250), (1000, 1000)]);
        assert_eq!(dropped, 0);
        assert_eq!(lookup(99), None);
        assert_eq!(lookup(100), Some((100, 250)));
        assert_eq!(lookup(249), Some((100, 250)));
        assert_eq!(lookup(250), None);
        assert_eq!(lookup(399), Some((300, 400)));
        assert_eq!(lookup(400), None);
        assert_eq!(lookup(1000), None);

        let too_many: Vec<(usize, usize)> =
            (0..CAPACITY + 10).map(|i| (i * 16, i * 16 + 8)).collect();
        assert_eq!(publish(&too_many), 10);
        assert_eq!(lookup(16 * 5 + 3), Some((80, 88)));
        assert_eq!(lookup(16 * (CAPACITY + 5) + 3), None);

        assert_eq!(publish(&[]), 0);
        assert_eq!(lookup(100), None);
    }
}
