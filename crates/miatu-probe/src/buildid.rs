//! Build ids of the loaded images, so the server can tell one build from
//! another and symbolise a stripped one later: the GNU build-id note on Linux,
//! `LC_UUID` on macOS. Read on the upload thread, never in the handler.
//!
//! Both readers only touch memory the dynamic loader says is mapped: program
//! headers and the note segments inside a loaded segment (Linux), Mach-O
//! headers and load commands of images dyld lists (macOS).
#![allow(
    unsafe_code,
    reason = "the loader's image lists and headers are only reachable through raw pointers"
)]
#![cfg_attr(
    not(any(target_os = "linux", target_os = "macos")),
    allow(dead_code, reason = "no reader on this target")
)]

/// A loaded image with a build id. `start..end` is its text on macOS, where
/// there is no `/proc/self/maps` to find it in; 0..0 on Linux.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Module {
    pub(crate) path: String,
    /// Lowercase hex, no separators.
    pub(crate) build_id: String,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

#[cfg_attr(
    not(target_os = "linux"),
    allow(dead_code, reason = "only ELF has notes")
)]
const MAX_BUILD_ID_BYTES: usize = 64;

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

/// The GNU build id in an ELF note section, if it has one.
#[cfg_attr(
    not(target_os = "linux"),
    allow(dead_code, reason = "only ELF has notes")
)]
pub(crate) fn gnu_build_id(notes: &[u8]) -> Option<String> {
    const NT_GNU_BUILD_ID: u32 = 3;
    let word = |at: usize| -> Option<u32> {
        Some(u32::from_ne_bytes(notes.get(at..at + 4)?.try_into().ok()?))
    };
    let align = |n: usize| n.checked_add(3).map(|n| n & !3);
    let mut at = 0;
    while at + 12 <= notes.len() {
        let name_size = usize::try_from(word(at)?).ok()?;
        let desc_size = usize::try_from(word(at + 4)?).ok()?;
        let kind = word(at + 8)?;
        let name_at = at + 12;
        let desc_at = name_at.checked_add(align(name_size)?)?;
        let next = desc_at.checked_add(align(desc_size)?)?;
        let name = notes.get(name_at..name_at.checked_add(name_size)?)?;
        if kind == NT_GNU_BUILD_ID && name == b"GNU\0" && desc_size <= MAX_BUILD_ID_BYTES {
            let desc = notes.get(desc_at..desc_at.checked_add(desc_size)?)?;
            return (!desc.is_empty()).then(|| hex(desc));
        }
        at = next;
    }
    None
}

#[cfg(target_os = "linux")]
pub(crate) fn modules() -> Vec<Module> {
    use std::ffi::{CStr, c_int, c_void};

    unsafe extern "C" fn visit(
        info: *mut libc::dl_phdr_info,
        _size: libc::size_t,
        data: *mut c_void,
    ) -> c_int {
        // SAFETY: `data` is the `&mut Vec<Module>` passed to `dl_iterate_phdr`
        // below, alive and not otherwise borrowed during the walk.
        let modules = unsafe { &mut *data.cast::<Vec<Module>>() };
        // SAFETY: the loader passes a valid `dl_phdr_info` for the duration
        // of the callback.
        let info = unsafe { &*info };
        if info.dlpi_phdr.is_null() {
            return 0;
        }
        // SAFETY: `dlpi_phdr` points at `dlpi_phnum` program headers of a
        // loaded object, valid during the callback.
        let headers =
            unsafe { std::slice::from_raw_parts(info.dlpi_phdr, usize::from(info.dlpi_phnum)) };
        let base = usize::try_from(info.dlpi_addr).unwrap_or(0);
        let loaded = |start: usize, end: usize| {
            headers.iter().any(|h| {
                let (Ok(at), Ok(size)) = (usize::try_from(h.p_vaddr), usize::try_from(h.p_memsz))
                else {
                    return false;
                };
                h.p_type == libc::PT_LOAD && at <= start && at.saturating_add(size) >= end
            })
        };
        for header in headers.iter().filter(|h| h.p_type == libc::PT_NOTE) {
            let (Ok(at), Ok(size)) = (
                usize::try_from(header.p_vaddr),
                usize::try_from(header.p_memsz),
            ) else {
                continue;
            };
            if size == 0 || size > 64 * 1024 || !loaded(at, at.saturating_add(size)) {
                continue;
            }
            // SAFETY: the note lies inside a `PT_LOAD` segment of this object,
            // which the loader has mapped readable at `base + p_vaddr`.
            let notes = unsafe { std::slice::from_raw_parts((base + at) as *const u8, size) };
            if let Some(build_id) = gnu_build_id(notes) {
                let path = if info.dlpi_name.is_null() {
                    String::new()
                } else {
                    // SAFETY: a non-null `dlpi_name` is a NUL-terminated path.
                    unsafe { CStr::from_ptr(info.dlpi_name) }
                        .to_string_lossy()
                        .into_owned()
                };
                let path = if path.is_empty() {
                    std::env::current_exe()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_default()
                } else {
                    path
                };
                modules.push(Module {
                    path,
                    build_id,
                    start: 0,
                    end: 0,
                });
                break;
            }
        }
        0
    }

    let mut modules: Vec<Module> = Vec::new();
    // SAFETY: `visit` matches the callback type and only uses `data` as the
    // `Vec` it is given; the walk is synchronous.
    unsafe {
        libc::dl_iterate_phdr(Some(visit), (&raw mut modules).cast::<c_void>());
    }
    modules
}

#[cfg(target_os = "macos")]
mod dyld {
    use std::ffi::{c_char, c_void};

    // dyld's image list (`<mach-o/dyld.h>`), declared here because the `libc`
    // crate deprecates its copies in favour of another crate.
    unsafe extern "C" {
        pub(super) fn _dyld_image_count() -> u32;
        pub(super) fn _dyld_get_image_header(index: u32) -> *const c_void;
        pub(super) fn _dyld_get_image_name(index: u32) -> *const c_char;
        pub(super) fn _dyld_get_image_vmaddr_slide(index: u32) -> isize;
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn modules() -> Vec<Module> {
    use std::ffi::CStr;

    const MH_MAGIC_64: u32 = 0xfeed_facf;
    const MACH_HEADER_64_BYTES: usize = 32;
    const LC_SEGMENT_64: u32 = 0x19;
    const LC_UUID: u32 = 0x1b;
    const MAX_COMMANDS_BYTES: usize = 1 << 20;

    let mut out = Vec::new();
    // SAFETY: `_dyld_image_count` has no preconditions.
    let count = unsafe { dyld::_dyld_image_count() };
    for index in 0..count {
        // SAFETY: any index below the count names an image; dyld returns null
        // for one unloaded meanwhile.
        let header = unsafe { dyld::_dyld_get_image_header(index) };
        // SAFETY: as above.
        let name = unsafe { dyld::_dyld_get_image_name(index) };
        // SAFETY: as above.
        let slide = unsafe { dyld::_dyld_get_image_vmaddr_slide(index) };
        if header.is_null() || name.is_null() {
            continue;
        }
        // SAFETY: dyld's header pointer is the start of a mapped Mach-O image,
        // whose 64-bit header is 32 bytes.
        let fixed =
            unsafe { std::slice::from_raw_parts(header.cast::<u8>(), MACH_HEADER_64_BYTES) };
        let word = |bytes: &[u8], at: usize| -> Option<u32> {
            Some(u32::from_ne_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
        };
        let (Some(magic), Some(ncmds), Some(size)) =
            (word(fixed, 0), word(fixed, 16), word(fixed, 20))
        else {
            continue;
        };
        let size = usize::try_from(size).unwrap_or(usize::MAX);
        if magic != MH_MAGIC_64 || size > MAX_COMMANDS_BYTES {
            continue;
        }
        let first = header.cast::<u8>().wrapping_add(MACH_HEADER_64_BYTES);
        // SAFETY: the load commands follow the header inside the mapped
        // `__TEXT` segment, `sizeofcmds` bytes long.
        let commands = unsafe { std::slice::from_raw_parts(first, size) };
        let (mut uuid, mut text) = (None, None);
        let mut at = 0;
        for _ in 0..ncmds {
            let (Some(cmd), Some(cmdsize)) = (word(commands, at), word(commands, at + 4)) else {
                break;
            };
            let cmdsize = usize::try_from(cmdsize).unwrap_or(0);
            if cmdsize < 8 {
                break;
            }
            if cmd == LC_UUID {
                uuid = commands.get(at + 8..at + 24).map(hex);
            } else if cmd == LC_SEGMENT_64
                && commands
                    .get(at + 8..at + 24)
                    .is_some_and(|n| n.starts_with(b"__TEXT\0"))
            {
                let long = |offset: usize| -> Option<u64> {
                    Some(u64::from_ne_bytes(
                        commands
                            .get(at + offset..at + offset + 8)?
                            .try_into()
                            .ok()?,
                    ))
                };
                if let (Some(address), Some(size)) = (long(24), long(32)) {
                    let start = usize::try_from(address)
                        .ok()
                        .and_then(|a| a.checked_add_signed(slide));
                    text = start.zip(usize::try_from(size).ok());
                }
            }
            at += cmdsize;
        }
        if let (Some(build_id), Some((start, size))) = (uuid, text) {
            out.push(Module {
                // SAFETY: a non-null image name is a NUL-terminated path.
                path: unsafe { CStr::from_ptr(name) }
                    .to_string_lossy()
                    .into_owned(),
                build_id,
                start,
                end: start.saturating_add(size),
            });
        }
    }
    out
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn modules() -> Vec<Module> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(name: &[u8], kind: u32, desc: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&u32::try_from(name.len()).unwrap().to_ne_bytes());
        out.extend_from_slice(&u32::try_from(desc.len()).unwrap().to_ne_bytes());
        out.extend_from_slice(&kind.to_ne_bytes());
        out.extend_from_slice(name);
        out.resize(out.len().next_multiple_of(4), 0);
        out.extend_from_slice(desc);
        out.resize(out.len().next_multiple_of(4), 0);
        out
    }

    #[test]
    fn the_gnu_note_is_found_among_others() {
        let mut notes = note(b"GNU\0", 1, &[0, 0, 0, 0, 3, 2, 0, 0]);
        notes.extend(note(b"stapsdt\0", 3, &[9; 5]));
        notes.extend(note(b"GNU\0", 3, &[0xde, 0xad, 0xbe, 0xef, 0x01]));
        assert_eq!(gnu_build_id(&notes).as_deref(), Some("deadbeef01"));
        assert_eq!(gnu_build_id(&notes[..notes.len() - 4]), None, "cut short");
        assert_eq!(gnu_build_id(&[]), None);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn this_test_binary_has_a_build_id() {
        let exe = std::env::current_exe().unwrap();
        let exe = exe.to_string_lossy();
        let modules = modules();
        let own = modules.iter().find(|m| m.path == exe);
        assert!(own.is_some(), "{exe} not in {modules:#?}");
        let own = own.unwrap();
        assert!(own.build_id.len() >= 32, "{own:?}");
        if cfg!(target_os = "macos") {
            let here = this_test_binary_has_a_build_id as *const () as usize;
            assert!(own.start <= here && here < own.end, "{own:?}");
        }
    }
}
