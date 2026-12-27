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

use std::ops::Range;

use finch_abi::traps::{HEADER_WORDS, Row, SITE_WORDS, Site, is_call, message};

const LIMIT: usize = 1024;

/// One bounded line. A long path keeps its end, which names the file.
pub(crate) struct Line {
    bytes: [u8; LIMIT],
    len: usize,
}

impl Line {
    pub(super) const fn new() -> Self {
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
    line.place(site, path);
    line.push(b"\n");
    line
}

impl Line {
    pub(super) fn place(&mut self, site: Site, path: &[u8]) {
        let line = self;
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
    }
}

/// A site and the texts of its row.
#[derive(Clone, Copy)]
pub(crate) struct Found<'a> {
    pub(crate) site: Site,
    pub(crate) path: &'a [u8],
    /// Empty outside of a test program and in code that no function wrote.
    pub(crate) name: &'a [u8],
    /// The address that led here.
    pub(crate) pc: usize,
}

/// Find the trap instruction at `pc`, or the checked call that returns there.
/// A call can end where a trap instruction begins, so the caller says which.
///
/// # Safety
/// Every row must point to a live record in the format that
/// `finch_abi::traps` defines, and stay unchanged for the returned texts. A table
/// that is not in the order of its functions gives a wrong answer, but no
/// unsound one.
// KANI: proof_trap_site_lookup
pub(crate) unsafe fn find(rows: &[Row], pc: usize, call: bool) -> Option<Found<'_>> {
    // The last function that starts before `pc`. A test program has a row for
    // every function, and each start of a task looks up a few frames.
    let after = rows.partition_point(|row| row.function.addr() <= pc);
    let row = rows.get(after.checked_sub(1)?)?;
    let offset = pc.checked_sub(row.function.addr())?;
    // SAFETY: This passes on the caller's contract.
    // KANI: proof_trap_site_lookup
    let (sites, path, name) = unsafe { record(row) };
    let site = sites
        .iter()
        .find(|site| site.offset as usize == offset && is_call(site.reason) == call)?;
    Some(Found {
        site: *site,
        path,
        name,
        pc,
    })
}

/// The addresses from the first function to the last site. Only generated code
/// is there, since the linker keeps the one section with it in one piece.
///
/// # Safety
/// As for [`find`].
// KANI: proof_trap_addresses_of_a_start
pub(crate) unsafe fn code(rows: &[Row]) -> Range<usize> {
    let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
        return 0..0;
    };
    // SAFETY: This passes on the caller's contract.
    // KANI: proof_trap_addresses_of_a_start
    let (sites, _, _) = unsafe { record(last) };
    let end = sites.iter().map(|site| site.offset as usize).max();
    first.function.addr()..last.function.addr() + end.map_or(0, |end| end + 1)
}

/// The sites, the path and the name of a row.
///
/// # Safety
/// As for [`find`].
// KANI: proof_trap_site_lookup
unsafe fn record(row: &Row) -> (&[Site], &[u8], &[u8]) {
    // SAFETY: The caller guarantees the header, all counted sites and the
    // bytes of both texts behind them. Site has the layout of four u32 words.
    // KANI: proof_trap_site_lookup
    unsafe {
        let count = row.sites.read() as usize;
        let path_bytes = row.sites.add(1).read() as usize;
        let name_bytes = row.sites.add(2).read() as usize;
        let first = row.sites.add(HEADER_WORDS);
        let path = first.add(count * SITE_WORDS).cast::<u8>();
        (
            std::slice::from_raw_parts(first.cast::<Site>(), count),
            std::slice::from_raw_parts(path, path_bytes),
            std::slice::from_raw_parts(path.add(path_bytes), name_bytes),
        )
    }
}

#[cfg(not(any(miri, kani)))]
pub(crate) use os::{AltStack, caller, install, near_caller, rows};

#[cfg(not(any(miri, kani)))]
mod os {
    use super::{Row, describe, find};
    use crate::sched::callers::{Caller, Frame, Frames};
    use crate::sched::segments;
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
        let found = unsafe {
            info.as_ref()
                .and_then(|i| find(rows(), i.si_addr().addr(), false))
        };
        if let Some(found) = found {
            let line = describe(found.site, found.path);
            let text = line.text();
            // SAFETY: The buffer is live and `write` is async-signal-safe.
            // A failed write leaves only the signal, as before.
            // KANI: proof_trap_site_lookup
            unsafe { libc::write(libc::STDERR_FILENO, text.as_ptr().cast(), text.len()) };
            crate::test_log::record_stop(text);
        }
        // SAFETY: Restoring the default action is async-signal-safe. On
        // return the same instruction runs again and stops the process.
        // KANI: proof_trap_site_lookup
        unsafe { libc::signal(libc::SIGILL, libc::SIG_DFL) };
    }

    /// Name the Finch line that called the current runtime function. Generated
    /// code has no unwind records, but only its first return address is
    /// needed, and the frames above that belong to this Rust library.
    pub(crate) fn caller() -> Option<Caller<'static>> {
        const DEPTH: usize = 64;
        /// The number of x29 or rbp in the platform's unwind tables.
        const FRAME_POINTER: i32 = if cfg!(target_arch = "aarch64") { 29 } else { 6 };
        struct Walk {
            rows: &'static [Row],
            left: usize,
            found: Option<Caller<'static>>,
        }
        // SAFETY: These declarations match the Itanium unwinder that std links.
        // KANI: proof_trap_site_lookup
        unsafe extern "C" {
            fn _Unwind_Backtrace(
                step: extern "C" fn(*mut libc::c_void, *mut libc::c_void) -> i32,
                data: *mut libc::c_void,
            ) -> i32;
            fn _Unwind_GetIP(context: *mut libc::c_void) -> usize;
            fn _Unwind_GetGR(context: *mut libc::c_void, register: i32) -> usize;
        }
        extern "C" fn step(context: *mut libc::c_void, data: *mut libc::c_void) -> i32 {
            const CONTINUE: i32 = 0;
            const STOP: i32 = 4;
            // SAFETY: The unwinder passes back the exclusive Walk below and a
            // live context. The table is immutable compiler output.
            // KANI: proof_trap_site_lookup
            unsafe {
                let walk = &mut *data.cast::<Walk>();
                let record = |context| {
                    let register = _Unwind_GetGR(context, FRAME_POINTER);
                    std::ptr::with_exposed_provenance::<Frame>(register)
                };
                let frames = |first| Frames::new(walk.rows, first, segments::waiting());
                let found = find(walk.rows, _Unwind_GetIP(context), true)
                    .map(|found| Caller::new(found, frames(record(context))));
                // The macOS unwinder stops before a frame without records.
                // Its ABI keeps the caller's x29 and return address at x29.
                #[cfg(target_os = "macos")]
                let found = found.or_else(|| {
                    let &Frame { above, back } = record(context).as_ref()?;
                    Some(Caller::new(find(walk.rows, back, true)?, frames(above)))
                });
                walk.found = found;
                walk.left -= 1;
                if walk.left == 0 || walk.found.is_some() {
                    STOP
                } else {
                    CONTINUE
                }
            }
        }
        let mut walk = Walk {
            rows: rows(),
            left: DEPTH,
            found: None,
        };
        // SAFETY: `step` never unwinds and `walk` outlives the call.
        // KANI: proof_trap_site_lookup
        unsafe { _Unwind_Backtrace(step, (&raw mut walk).cast()) };
        walk.found
    }

    /// [`caller`] for the start of a task in a test, where the unwinder would take
    /// most of the time. On arm64 Rust keeps the frame pointer of every function
    /// that calls another one, and a task begins with zero in x29.
    #[cfg(target_arch = "aarch64")]
    pub(crate) fn near_caller() -> Option<Caller<'static>> {
        let frame: *const Frame;
        // SAFETY: This copies x29 and changes nothing.
        // KANI: proof_trap_addresses_of_a_start
        unsafe {
            std::arch::asm!("mov {}, x29", out(reg) frame, options(nomem, nostack, preserves_flags));
        }
        // SAFETY: These are the rows of the running program. On a task, x29 leads
        // to the live records of this runtime, then to those of generated code.
        // KANI: proof_trap_addresses_of_a_start
        unsafe { Caller::above(rows(), frame, segments::waiting()) }
    }

    /// Rust keeps no frame pointers on x64.
    #[cfg(not(target_arch = "aarch64"))]
    pub(crate) fn near_caller() -> Option<Caller<'static>> {
        caller()
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn rows() -> &'static [Row] {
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

    /// The address of a linker symbol, or null when no object defines it.
    /// A program without traps has no section, so the symbols must be weak.
    /// That applies to one object file only, and rustc spreads this module over
    /// several. So each reference carries its own `.weak`. The address comes from
    /// the global offset table, since a missing symbol has none near the code.
    #[cfg(target_os = "linux")]
    macro_rules! weak_address {
        ($name:literal) => {{
            let address: *const Row;
            // SAFETY: This reads one entry of the global offset table, which the
            // loader filled before main. It changes no memory, stack or flags.
            // KANI: proof_trap_site_lookup
            unsafe {
                #[cfg(target_arch = "aarch64")]
                std::arch::asm!(
                    concat!(".weak ", $name),
                    concat!("adrp {0}, :got:", $name),
                    concat!("ldr {0}, [{0}, :got_lo12:", $name, "]"),
                    out(reg) address,
                    options(pure, readonly, nostack, preserves_flags)
                );
                #[cfg(target_arch = "x86_64")]
                std::arch::asm!(
                    concat!(".weak ", $name),
                    concat!("mov {0}, qword ptr [rip + ", $name, "@GOTPCREL]"),
                    out(reg) address,
                    options(pure, readonly, nostack, preserves_flags)
                );
            }
            address
        }};
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn rows() -> &'static [Row] {
        let first = weak_address!("__start_finch_traps");
        let size = weak_address!("__stop_finch_traps")
            .addr()
            .wrapping_sub(first.addr());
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
        let mut words = vec![sites.len() as u32, 7, 0];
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
            unsafe { find(&rows, base + offset, false) }.map(|found| {
                String::from_utf8_lossy(describe(found.site, found.path).text()).into_owned()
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
