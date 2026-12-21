//! Say why a program stopped at a trap instruction.
//!
//! Checked arithmetic costs one branch to an illegal instruction. The
//! compiler lists those instructions in [`finch_abi::traps`]. When one runs,
//! the handler prints its meaning and source line, restores the previous
//! action and returns. The instruction runs again and the process stops with
//! the same signal as before, so shells, tests and debuggers see no change.
//!
//! The handler may interrupt any code. It reads immutable tables, formats
//! into a fixed buffer and calls `write` once. It never allocates or locks.

use finch_abi::traps::{HEADER_WORDS, Row, SITE_WORDS, Site, message};

const LIMIT: usize = 1024;

/// One bounded line. A long path keeps its end, which names the file.
pub(crate) struct Line {
    bytes: [u8; LIMIT],
    len: usize,
}

impl Line {
    const fn new() -> Self {
        Self {
            bytes: [0; LIMIT],
            len: 0,
        }
    }

    fn push(&mut self, text: &[u8]) {
        for &byte in text {
            if let Some(slot) = self.bytes.get_mut(self.len) {
                *slot = byte;
                self.len += 1;
            }
        }
    }

    fn number(&mut self, mut value: u32) {
        let mut digits = [0_u8; 10];
        let mut start = digits.len();
        for slot in digits.iter_mut().rev() {
            *slot = b'0' + (value % 10) as u8;
            start -= 1;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        self.push(digits.get(start..).unwrap_or_default());
    }

    pub(crate) fn text(&self) -> &[u8] {
        self.bytes.get(..self.len).unwrap_or_default()
    }
}

pub(crate) fn describe(site: Site, path: &[u8]) -> Line {
    let mut line = Line::new();
    line.push(b"finch runtime trap: ");
    line.push(message(site.reason).as_bytes());
    line.push(if site.line == 0 { b" in " } else { b" at " });
    // Leave room for the longest message, both numbers and punctuation.
    let tail = path.len().saturating_sub(LIMIT - 128);
    line.push(path.get(tail..).unwrap_or_default());
    if site.line > 0 {
        line.push(b":");
        line.number(site.line);
        line.push(b":");
        line.number(site.column);
    }
    line.push(b"\n");
    line
}

/// Find the trap instruction at `pc`.
///
/// # Safety
/// Every row must point to a live record in the format that
/// `finch_abi::traps` defines, and stay unchanged for the returned path.
// KANI: proof_trap_site_lookup
pub(crate) unsafe fn find(rows: &[Row], pc: usize) -> Option<(Site, &[u8])> {
    for row in rows {
        let Some(offset) = pc.checked_sub(row.function.addr()) else {
            continue;
        };
        // SAFETY: The caller guarantees the header, all counted sites and the
        // path bytes behind them. Site has the layout of four u32 words.
        // KANI: proof_trap_site_lookup
        let (sites, path) = unsafe {
            let count = row.sites.read() as usize;
            let bytes = row.sites.add(1).read() as usize;
            let first = row.sites.add(HEADER_WORDS);
            let path = first.add(count * SITE_WORDS).cast::<u8>();
            (
                std::slice::from_raw_parts(first.cast::<Site>(), count),
                std::slice::from_raw_parts(path, bytes),
            )
        };
        if let Some(site) = sites.iter().find(|site| site.offset as usize == offset) {
            return Some((*site, path));
        }
    }
    None
}

#[cfg(not(any(miri, kani)))]
pub(crate) use os::{AltStack, install};

#[cfg(not(any(miri, kani)))]
mod os {
    use super::{Row, describe, find};
    use nix::sys::signal::{self, SaFlags, SigAction, SigHandler, SigSet, Signal};
    use std::sync::atomic::{AtomicBool, Ordering};

    static STOPPING: AtomicBool = AtomicBool::new(false);

    /// Restore the action that was in place before the program started.
    pub(crate) struct Installed(SigAction);

    pub(crate) fn install() -> Option<Installed> {
        let action = SigAction::new(
            SigHandler::SigAction(stop),
            SaFlags::SA_SIGINFO | SaFlags::SA_ONSTACK,
            SigSet::empty(),
        );
        // SAFETY: `stop` calls only async-signal-safe functions. Startup
        // installs it before any worker can run generated code.
        // KANI: proof_trap_site_lookup
        let previous = unsafe { signal::sigaction(Signal::SIGILL, &action) }.ok()?;
        Some(Installed(previous))
    }

    impl Drop for Installed {
        fn drop(&mut self) {
            // SAFETY: This is the previous action that the OS returned.
            // KANI: proof_trap_site_lookup
            let _ = unsafe { signal::sigaction(Signal::SIGILL, &self.0) };
        }
    }

    extern "C" fn stop(_: i32, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
        if STOPPING.swap(true, Ordering::AcqRel) {
            // Another worker is reporting. Its trap ends the process.
            loop {
                // SAFETY: `pause` has no arguments and is async-signal-safe.
                // KANI: proof_trap_site_lookup
                unsafe { libc::pause() };
            }
        }
        // SAFETY: SA_SIGINFO supplies a valid record. For SIGILL its address
        // is the instruction. The linker built the table from compiler
        // output, and it stays mapped for the life of the process.
        // KANI: proof_trap_site_lookup
        let found = unsafe { info.as_ref().and_then(|i| find(rows(), i.si_addr().addr())) };
        if let Some((site, path)) = found {
            let line = describe(site, path);
            let text = line.text();
            // SAFETY: The buffer is live and `write` is async-signal-safe.
            // A failed write leaves only the signal, as before.
            // KANI: proof_trap_site_lookup
            unsafe { libc::write(libc::STDERR_FILENO, text.as_ptr().cast(), text.len()) };
        }
        // SAFETY: Restoring the default action is async-signal-safe. On
        // return the same instruction runs again and stops the process.
        // KANI: proof_trap_site_lookup
        unsafe { libc::signal(libc::SIGILL, libc::SIG_DFL) };
    }

    #[cfg(target_os = "macos")]
    fn rows() -> &'static [Row] {
        // SAFETY: Both declarations match the macOS SDK headers.
        // KANI: proof_trap_site_lookup
        unsafe extern "C" {
            fn _dyld_get_image_header(index: u32) -> *const libc::c_void;
            fn getsectiondata(
                header: *const libc::c_void,
                segment: *const libc::c_char,
                section: *const libc::c_char,
                size: *mut libc::c_ulong,
            ) -> *const Row;
        }
        let mut size = 0;
        // SAFETY: Image zero is the main program. Both names end in NUL and
        // match the section that the compiler writes. dyld applied every
        // relocation before main.
        // KANI: proof_trap_site_lookup
        unsafe {
            let first = getsectiondata(
                _dyld_get_image_header(0),
                c"__DATA".as_ptr(),
                c"__finch_traps".as_ptr(),
                &mut size,
            );
            slice(first, size as usize)
        }
    }

    // A program without traps has no section, so both symbols must be weak.
    #[cfg(target_os = "linux")]
    std::arch::global_asm!(".weak __start_finch_traps", ".weak __stop_finch_traps");

    #[cfg(target_os = "linux")]
    fn rows() -> &'static [Row] {
        // SAFETY: Only the addresses of these linker symbols are used.
        // KANI: proof_trap_site_lookup
        unsafe extern "C" {
            #[link_name = "__start_finch_traps"]
            static START: [Row; 0];
            #[link_name = "__stop_finch_traps"]
            static STOP: [Row; 0];
        }
        let first = (&raw const START).cast::<Row>();
        let size = (&raw const STOP).addr().wrapping_sub(first.addr());
        // SAFETY: The linker defines both ends of the joined section, or
        // leaves both null when no object has one.
        // KANI: proof_trap_site_lookup
        unsafe { slice(first, size) }
    }

    /// # Safety
    /// `first` must be null or start `size` bytes of immutable rows.
    // KANI: proof_trap_site_lookup
    unsafe fn slice(first: *const Row, size: usize) -> &'static [Row] {
        if first.is_null() {
            return &[];
        }
        // SAFETY: The caller supplies the exact bounds of the section.
        // KANI: proof_trap_site_lookup
        unsafe { std::slice::from_raw_parts(first, size / size_of::<Row>()) }
    }

    /// A green thread can trap with little stack left. Give each worker
    /// separate space for the signal frame and the handler.
    pub(crate) struct AltStack(Option<Box<[u8]>>);

    const ALT_BYTES: usize = 64 * 1024;

    impl AltStack {
        pub(crate) fn new() -> Self {
            // SAFETY: A null new stack only queries this thread's setting.
            // The new memory stays owned until Drop disables it, on the same
            // thread. A failure leaves the handler on the task's stack.
            // KANI: proof_trap_site_lookup
            unsafe {
                let mut old: libc::stack_t = std::mem::zeroed();
                if libc::sigaltstack(std::ptr::null(), &mut old) != 0
                    || old.ss_flags & libc::SS_DISABLE == 0
                {
                    return Self(None);
                }
                let mut memory = vec![0; ALT_BYTES].into_boxed_slice();
                let mut stack: libc::stack_t = std::mem::zeroed();
                stack.ss_sp = memory.as_mut_ptr().cast();
                stack.ss_size = memory.len();
                let set = libc::sigaltstack(&stack, std::ptr::null_mut()) == 0;
                Self(set.then_some(memory))
            }
        }
    }

    impl Drop for AltStack {
        fn drop(&mut self) {
            if self.0.is_some() {
                // SAFETY: This thread installed the stack and is not on it.
                // KANI: proof_trap_site_lookup
                unsafe {
                    let mut off: libc::stack_t = std::mem::zeroed();
                    off.ss_flags = libc::SS_DISABLE;
                    off.ss_size = ALT_BYTES;
                    libc::sigaltstack(&off, std::ptr::null_mut());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use finch_abi::traps::{NIL, OVERFLOW};

    fn record(sites: &[[u32; 4]], path: &[u8; 8]) -> Vec<u32> {
        let mut words = vec![sites.len() as u32, 7];
        words.extend(sites.iter().flatten());
        for part in path.chunks_exact(4) {
            words.push(u32::from_ne_bytes(part.try_into().expect("four bytes")));
        }
        words
    }

    #[test]
    fn finds_the_exact_instruction_and_names_its_line() {
        let code = [0_u8; 64];
        let first = record(&[[4, 2, 9, OVERFLOW]], b"a.finch\0");
        let second = record(&[[0, 7, 1, NIL], [8, 0, 0, NIL]], b"b.finch\0");
        let rows = [
            Row {
                function: code.as_ptr(),
                sites: first.as_ptr(),
            },
            Row {
                function: code[32..].as_ptr(),
                sites: second.as_ptr(),
            },
        ];
        let base = code.as_ptr().addr();
        let at = |offset: usize| {
            // SAFETY: Both records and the rows outlive the lookup.
            unsafe { find(&rows, base + offset) }.map(|(site, path)| {
                String::from_utf8_lossy(describe(site, path).text()).into_owned()
            })
        };
        assert_eq!(
            at(4).as_deref(),
            Some("finch runtime trap: integer overflow at a.finch:2:9\n")
        );
        assert_eq!(
            at(32).as_deref(),
            Some("finch runtime trap: force unwrap of nil at b.finch:7:1\n")
        );
        assert_eq!(
            at(40).as_deref(),
            Some("finch runtime trap: force unwrap of nil in b.finch\n")
        );
        assert_eq!(at(5), None);
        assert_eq!(at(36), None);
    }

    #[test]
    fn a_long_path_keeps_the_file_name_and_line() {
        let mut path = vec![b'x'; 5000];
        path.extend(b"/main.finch");
        let site = Site {
            offset: 0,
            line: u32::MAX,
            column: u32::MAX,
            reason: OVERFLOW,
        };
        let line = describe(site, &path);
        assert!(
            line.text()
                .ends_with(b"/main.finch:4294967295:4294967295\n")
        );
    }
}
