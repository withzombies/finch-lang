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

use finch_abi::traps::{CALL, HEADER_WORDS, LIBRARY_CALL, Row, SITE_WORDS, Site, message};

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
    line.place(site, path);
    line.push(b"\n");
    line
}

impl Line {
    fn place(&mut self, site: Site, path: &[u8]) {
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

/// Find the trap instruction at `pc`, or the checked call that returns there.
/// A call can end where a trap instruction begins, so the caller says which.
///
/// # Safety
/// Every row must point to a live record in the format that
/// `finch_abi::traps` defines, and stay unchanged for the returned path.
// KANI: proof_trap_site_lookup
pub(crate) unsafe fn find(rows: &[Row], pc: usize, call: bool) -> Option<(Site, &[u8])> {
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
        if let Some(site) = sites.iter().find(|site| {
            site.offset as usize == offset && matches!(site.reason, CALL | LIBRARY_CALL) == call
        }) {
            return Some((*site, path));
        }
    }
    None
}

#[cfg(not(any(miri, kani)))]
pub(crate) use os::{AltStack, caller, install, outside};

/// The two words that generated code saves when it enters a function.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Frame {
    /// The record of the calling function.
    pub(crate) above: *const Frame,
    /// The return address in the calling function.
    pub(crate) back: usize,
}

/// The Finch call that led to the current runtime function.
pub(crate) struct Caller<'a> {
    pub(crate) site: Site,
    path: &'a [u8],
    /// The frame record of the calling function if that belongs to the library.
    frame: Option<*const Frame>,
}

impl<'a> Caller<'a> {
    pub(crate) fn new(site: Site, path: &'a [u8], frame: *const Frame) -> Self {
        Self {
            site,
            path,
            frame: (site.reason == LIBRARY_CALL).then_some(frame),
        }
    }

    pub(crate) fn line(&self) -> Line {
        let mut line = Line::new();
        line.place(self.site, self.path);
        line
    }

    /// `file:line`, as in the failures of a test.
    pub(crate) fn place(&self) -> String {
        let path = String::from_utf8_lossy(self.path);
        format!("{path}:{}", self.site.line)
    }

    /// Return whether it waits for a key. A second lock is then a closure that
    /// waits for itself.
    pub(crate) fn waits_for_key(&self) -> bool {
        finch_abi::traps::KEY_FILES
            .iter()
            .any(|file| self.path == file.as_bytes())
    }

    /// Go up to the first caller outside the library. Every function in between
    /// has rows, so all frames that this reads belong to generated code, which
    /// keeps frame pointers. Stop at the last known caller otherwise.
    ///
    /// # Safety
    /// `rows` describes the running program. The frame record of this caller and
    /// those of the generated functions above it are live.
    // KANI: proof_trap_caller_outside_the_library
    #[cfg_attr(any(miri, kani), allow(dead_code))]
    pub(crate) unsafe fn outside(mut self, rows: &'a [Row]) -> Self {
        const DEPTH: usize = 32;
        for _ in 0..DEPTH {
            let Some(frame) = self.frame else { break };
            // SAFETY: A row named the function of this frame, so it is generated
            // code. Its record holds the caller's record and the return address.
            // The caller of this function keeps both live.
            // KANI: proof_trap_caller_outside_the_library
            let next = unsafe {
                let Frame { above, back } = frame.read();
                find(rows, back, true).map(|(site, path)| Self::new(site, path, above))
            };
            let Some(next) = next else { break };
            self = next;
        }
        self
    }
}

/// The model checkers have no native frames to read.
#[cfg(any(miri, kani))]
pub(crate) fn caller() -> Option<Caller<'static>> {
    None
}
#[cfg(any(miri, kani))]
pub(crate) fn outside(caller: Caller<'static>) -> Caller<'static> {
    caller
}

#[cfg(not(any(miri, kani)))]
mod os {
    use super::{Caller, Frame, Row, describe, find};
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
        if let Some((site, path)) = found {
            let line = describe(site, path);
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
        const DEPTH: usize = 24;
        /// The number of x29 or rbp in the platform's unwind tables.
        const FRAME_POINTER: i32 = if cfg!(target_arch = "aarch64") { 29 } else { 6 };
        struct Walk {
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
                let found = find(rows(), _Unwind_GetIP(context), true)
                    .map(|(site, path)| Caller::new(site, path, record(context)));
                // The macOS unwinder stops before a frame without records.
                // Its ABI keeps the caller's x29 and return address at x29.
                #[cfg(target_os = "macos")]
                let found = found.or_else(|| {
                    let &Frame { above, back } = record(context).as_ref()?;
                    let (site, path) = find(rows(), back, true)?;
                    Some(Caller::new(site, path, above))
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
            left: DEPTH,
            found: None,
        };
        // SAFETY: `step` never unwinds and `walk` outlives the call.
        // KANI: proof_trap_site_lookup
        unsafe { _Unwind_Backtrace(step, (&raw mut walk).cast()) };
        walk.found
    }

    /// Name the first caller outside the standard library. The frames must still
    /// be those that [`caller`] saw.
    pub(crate) fn outside(caller: Caller<'static>) -> Caller<'static> {
        // SAFETY: The program is stopping in a runtime call of this task, so the
        // generated functions that led here cannot return. The compiler's table
        // is immutable.
        // KANI: proof_trap_caller_outside_the_library
        unsafe { caller.outside(rows()) }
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
    fn rows() -> &'static [Row] {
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
            unsafe { find(&rows, base + offset, false) }.map(|(site, path)| {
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
