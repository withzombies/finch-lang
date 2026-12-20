//! Checked stack and context memory shared by the arm64 and x64 assembly proofs.

/// Fault detected by the checked operational semantics interpreter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecFault {
    /// Memory access was not 8-byte aligned.
    UnalignedAccess(u64),
    /// Stack pointer was not 16-byte aligned when dereferencing `[sp, ...]`.
    UnalignedStackPointer(u64),
    /// Memory access fell outside all mapped regions.
    OutOfBounds(u64),
    /// Attempted write to a read-only region.
    ReadOnlyWrite(u64),
    /// Address calculation wrapped/overflowed 64-bit unsigned space.
    AddressOverflow,
    /// Execution stepped past the end of the instruction slice without `ret`/`brk`.
    FellOffEnd,
    /// No x64 instruction in the verified subset starts at this byte.
    InvalidInstruction(usize),
    /// Loading MXCSR with reserved high bits set would fault on x64.
    ReservedMxcsr,
    /// Step budget exceeded.
    StepLimitExceeded,
}

/// One fixed-capacity checked 64-bit-word memory region (stack or `CpuContext` buffer).
#[derive(Debug, Clone)]
pub struct CheckedRegion<const WORDS: usize> {
    /// Base byte address (must be 8-byte aligned).
    pub base: u64,
    /// Whether writes are allowed.
    pub writable: bool,
    /// 8-byte words backing `[base .. base + WORDS * 8)`.
    pub words: [u64; WORDS],
    /// Bitmask / count tracking which word offsets were written.
    pub written: [bool; WORDS],
}

impl<const WORDS: usize> CheckedRegion<WORDS> {
    /// Creates a zero-initialized checked region at `base`.
    pub const fn new(base: u64, writable: bool) -> Self {
        Self {
            base,
            writable,
            words: [0u64; WORDS],
            written: [false; WORDS],
        }
    }

    /// Byte length of this region.
    pub const fn byte_len(&self) -> u64 {
        (WORDS as u64) * 8
    }

    fn contains(&self, addr: u64) -> bool {
        addr >= self.base && (addr - self.base) < self.byte_len()
    }

    /// Reads one 8-byte aligned `u64` at `addr`.
    pub fn read_u64(&self, addr: u64) -> Result<u64, ExecFault> {
        if (addr & 7) != 0 {
            return Err(ExecFault::UnalignedAccess(addr));
        }
        if !self.contains(addr) {
            return Err(ExecFault::OutOfBounds(addr));
        }
        let idx = ((addr - self.base) / 8) as usize;
        if idx >= WORDS {
            return Err(ExecFault::OutOfBounds(addr));
        }
        Ok(self.words[idx])
    }

    /// Writes one 8-byte aligned `u64` at `addr`.
    pub fn write_u64(&mut self, addr: u64, val: u64) -> Result<(), ExecFault> {
        if (addr & 7) != 0 {
            return Err(ExecFault::UnalignedAccess(addr));
        }
        if !self.contains(addr) {
            return Err(ExecFault::OutOfBounds(addr));
        }
        if !self.writable {
            return Err(ExecFault::ReadOnlyWrite(addr));
        }
        let idx = ((addr - self.base) / 8) as usize;
        if idx >= WORDS {
            return Err(ExecFault::OutOfBounds(addr));
        }
        self.words[idx] = val;
        self.written[idx] = true;
        Ok(())
    }
}

/// Checked memory interface used by the AArch64 operational semantics interpreter.
pub trait CheckedMemory {
    /// Reads one aligned 64-bit word at `addr`.
    fn read_u64(&self, addr: u64) -> Result<u64, ExecFault>;
    /// Writes one aligned 64-bit word at `addr`.
    fn write_u64(&mut self, addr: u64, val: u64) -> Result<(), ExecFault>;
}

impl<const WORDS: usize> CheckedMemory for CheckedRegion<WORDS> {
    fn read_u64(&self, addr: u64) -> Result<u64, ExecFault> {
        CheckedRegion::read_u64(self, addr)
    }

    fn write_u64(&mut self, addr: u64, val: u64) -> Result<(), ExecFault> {
        CheckedRegion::write_u64(self, addr, val)
    }
}

/// Two disjoint checked memory regions (e.g., `from_ctx` and `to_ctx`, or `caller_stack` and `native_stack`).
pub struct TwoRegionMemory<const A: usize, const B: usize> {
    pub a: CheckedRegion<A>,
    pub b: CheckedRegion<B>,
}

impl<const A: usize, const B: usize> CheckedMemory for TwoRegionMemory<A, B> {
    fn read_u64(&self, addr: u64) -> Result<u64, ExecFault> {
        if self.a.contains(addr) {
            self.a.read_u64(addr)
        } else if self.b.contains(addr) {
            self.b.read_u64(addr)
        } else {
            Err(ExecFault::OutOfBounds(addr))
        }
    }

    fn write_u64(&mut self, addr: u64, val: u64) -> Result<(), ExecFault> {
        if self.a.contains(addr) {
            self.a.write_u64(addr, val)
        } else if self.b.contains(addr) {
            self.b.write_u64(addr, val)
        } else {
            Err(ExecFault::OutOfBounds(addr))
        }
    }
}
