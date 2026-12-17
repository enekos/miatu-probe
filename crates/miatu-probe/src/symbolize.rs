//! Address to function, file and line, in-process and off the application's
//! threads.
//!
//! The `backtrace` crate does the work: it is the reader the standard library
//! uses for panic backtraces, so it already knows how to find the loaded
//! images and their debug info on every target (DWARF in the binary, split
//! debug info, dSYM bundles and the object files a macOS dev build points at),
//! resolves inlined frames and demangles. Using `addr2line` or `gimli`
//! directly would mean rebuilding that image discovery here.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Arc;

use crate::sampler;

/// Distinct addresses remembered between windows. The cache is emptied when
/// it fills up, which bounds it without tracking recency.
const CACHE_CAPACITY: usize = 65_536;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Frame {
    pub(crate) name: String,
    pub(crate) file: Option<String>,
    pub(crate) line: u32,
}

#[derive(Debug, Default)]
pub(crate) struct Symbolizer {
    cache: HashMap<usize, Arc<[Frame]>>,
}

impl Symbolizer {
    /// Frames at `address`, innermost (inlined) first; empty when unknown.
    pub(crate) fn resolve(&mut self, address: usize) -> Arc<[Frame]> {
        if let Some(frames) = self.cache.get(&address) {
            return Arc::clone(frames);
        }
        if self.cache.len() >= CACHE_CAPACITY {
            self.cache.clear();
        }
        let frames: Arc<[Frame]> = lookup(address).into();
        self.cache.insert(address, Arc::clone(&frames));
        frames
    }

    /// Releases the debug info the reader keeps mapped and parsed. Addresses
    /// already resolved stay cached here.
    pub(crate) fn release_debug_info(&self) {
        backtrace::clear_symbol_cache();
    }
}

fn lookup(address: usize) -> Vec<Frame> {
    let mut frames = Vec::new();
    // `resolve` treats its argument as a return address and looks up the byte
    // before it; the addresses here already point into the instruction.
    let query = address.saturating_add(1) as *mut c_void;
    backtrace::resolve(query, |symbol| {
        let Some(name) = symbol.name() else {
            return;
        };
        frames.push(Frame {
            name: format!("{name:#}"),
            file: symbol
                .filename()
                .map(|path| path.to_string_lossy().into_owned()),
            line: symbol.lineno().unwrap_or(0),
        });
    });
    if frames.is_empty()
        && let Some(name) = sampler::loader_symbol(address)
    {
        frames.push(Frame {
            name: format!("{:#}", rustc_demangle(&name)),
            file: None,
            line: 0,
        });
    }
    frames
}

fn rustc_demangle(name: &str) -> backtrace::SymbolName<'_> {
    backtrace::SymbolName::new(name.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[inline(never)]
    fn landmark() -> u32 {
        std::hint::black_box(line!())
    }

    #[test]
    fn resolves_a_function_in_this_binary_and_caches_it() {
        let mut symbolizer = Symbolizer::default();
        let address = landmark as *const () as usize;
        let frames = symbolizer.resolve(address);
        let last = frames.last().expect("the test binary has symbols");
        assert!(
            last.name.ends_with("symbolize::tests::landmark"),
            "{last:?}"
        );
        assert!(
            !last.name.contains("::h"),
            "hash suffix not stripped: {last:?}"
        );
        assert!(
            last.file
                .as_deref()
                .is_some_and(|f| f.ends_with("symbolize.rs")),
            "{last:?}"
        );
        assert!(last.line > 0);
        assert!(Arc::ptr_eq(&frames, &symbolizer.resolve(address)));
        landmark();
    }

    #[test]
    fn unknown_address_resolves_to_nothing() {
        assert!(Symbolizer::default().resolve(8).is_empty());
    }
}
