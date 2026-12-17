//! 32-bit ARMv8-A machine-code decoder and operational semantics interpreter for
//! verifying Finch's AArch64 runtime assembly routines (`_finch_context_switch`,
//! `_finch_task_trampoline`, and `_finch_call_on_stack`).
//!
//! This module is 100% panic-free safe Rust (outside the live code-memory test
//! extraction under `#[cfg(all(test, any(target_os = "macos", target_os = "linux"), target_arch = "aarch64", not(miri)))]`)
//! so both Kani (CBMC) and Miri can symbolically and dynamically verify the exact
//! machine-code semantics of the assembled AArch64 stubs.

/// Addressing mode for ARMv8-A `STP`/`LDP` instructions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairAddrMode {
    /// `[base, #offset]` (base register unchanged).
    SignedOffset,
    /// `[base, #offset]!` (base register updated before memory access).
    PreIndex,
    /// `[base], #offset` (base register updated after memory access).
    PostIndex,
}

/// Decoded ARMv8-A instruction subset used by `finch-rt`'s AArch64 assembly stubs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arm64Insn {
    /// `mov Xd, sp` (encoded as `ADD Xd, SP, #0`).
    MovRegFromSp { dst: u8 },
    /// `mov sp, Xn` (encoded as `ADD SP, Xn, #0`).
    MovSpFromReg { src: u8 },
    /// `mov Xd, Xm` (encoded as `ORR Xd, XZR, Xm`).
    MovReg { dst: u8, src: u8 },
    /// `str Xt, [Xn|SP, #offset]` (64-bit unsigned-offset store).
    Str64 {
        rt: u8,
        rn: u8,
        offset: i32,
        base_is_sp: bool,
    },
    /// `ldr Xt, [Xn|SP, #offset]` (64-bit unsigned-offset load).
    Ldr64 {
        rt: u8,
        rn: u8,
        offset: i32,
        base_is_sp: bool,
    },
    /// `stp Xt1, Xt2, [Xn|SP, #offset]` (64-bit GP pair store).
    Stp64 {
        rt1: u8,
        rt2: u8,
        rn: u8,
        offset: i32,
        mode: PairAddrMode,
        base_is_sp: bool,
    },
    /// `ldp Xt1, Xt2, [Xn|SP, #offset]` (64-bit GP pair load).
    Ldp64 {
        rt1: u8,
        rt2: u8,
        rn: u8,
        offset: i32,
        mode: PairAddrMode,
        base_is_sp: bool,
    },
    /// `stp Dt1, Dt2, [Xn|SP, #offset]` (64-bit SIMD/FP pair store).
    StpD64 {
        dt1: u8,
        dt2: u8,
        rn: u8,
        offset: i32,
        mode: PairAddrMode,
        base_is_sp: bool,
    },
    /// `ldp Dt1, Dt2, [Xn|SP, #offset]` (64-bit SIMD/FP pair load).
    LdpD64 {
        dt1: u8,
        dt2: u8,
        rn: u8,
        offset: i32,
        mode: PairAddrMode,
        base_is_sp: bool,
    },
    /// `and Xd|SP, Xn, #imm64` (64-bit logical immediate AND).
    AndImm64 {
        dst: u8,
        src: u8,
        imm: u64,
        dst_is_sp: bool,
    },
    /// `blr Xn` (branch with link to register).
    Blr { rn: u8 },
    /// `ret Xn` (return to register; `ret` uses `rn == 30`).
    Ret { rn: u8 },
    /// `brk #imm16` (software breakpoint / trap).
    Brk { imm: u16 },
}

/// Error returned when a 32-bit machine-code word is outside the verified ARMv8-A subset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// Opcode does not match any verified instruction encoding.
    UnknownOpcode(u32),
    /// Invalid ARMv8-A logical bitmask immediate encoding.
    InvalidBitmaskImm(u32),
}

/// Decodes a 64-bit ARMv8-A logical bitmask immediate (`DecodeBitMasks(N, imms, immr)`).
pub fn decode_bitmask_imm64(n: u32, immr: u32, imms: u32) -> Option<u64> {
    let combined = ((n & 1) << 6) | ((!imms) & 0x3F);
    if combined == 0 {
        return None;
    }
    let len = 31 - combined.leading_zeros();
    if !(1..=6).contains(&len) {
        return None;
    }
    let esize = 1u32 << len;
    let levels = esize - 1;
    let s = imms & levels;
    if s == levels {
        return None;
    }
    let r = immr & levels;
    let ones = s + 1;
    // `s < levels <= 63` implies `ones <= 63`, so `1u64 << ones` never shifts by >= 64.
    let welem = (1u64 << ones) - 1;
    let rotated = if r == 0 {
        welem
    } else if esize == 64 {
        welem.rotate_right(r)
    } else {
        let mask = (1u64 << esize) - 1;
        ((welem >> r) | (welem << (esize - r))) & mask
    };

    // Replicate `esize`-bit pattern across all 64 bits.
    let mut result = 0u64;
    let mut shift = 0u32;
    while shift < 64 {
        result |= rotated << shift;
        shift += esize;
    }
    Some(result)
}

/// Decodes one 32-bit ARMv8-A machine-code instruction word.
pub fn decode_arm64_insn(word: u32) -> Result<Arm64Insn, DecodeError> {
    // 1. `ADD (immediate)` 64-bit with `imm12 == 0, sh == 0`: `mov Xd, sp` / `mov sp, Xn`.
    if (word & 0xFFC0_0000) == 0x9100_0000 {
        let imm12 = (word >> 10) & 0xFFF;
        let rn = ((word >> 5) & 0x1F) as u8;
        let rd = (word & 0x1F) as u8;
        if imm12 == 0 {
            if rn == 31 && rd < 31 {
                return Ok(Arm64Insn::MovRegFromSp { dst: rd });
            }
            if rd == 31 && rn < 31 {
                return Ok(Arm64Insn::MovSpFromReg { src: rn });
            }
        }
        return Err(DecodeError::UnknownOpcode(word));
    }

    // 2. `ORR (shifted register)` 64-bit alias `mov Xd, Xm` (`ORR Xd, XZR, Xm`).
    if (word & 0xFFE0_FFE0) == 0xAA00_03E0 {
        let rm = ((word >> 16) & 0x1F) as u8;
        let rd = (word & 0x1F) as u8;
        if rm < 31 && rd < 31 {
            return Ok(Arm64Insn::MovReg { dst: rd, src: rm });
        }
        return Err(DecodeError::UnknownOpcode(word));
    }

    // 3. 64-bit `STR` / `LDR` (unsigned offset).
    if (word & 0xFFC0_0000) == 0xF900_0000 {
        let imm12 = ((word >> 10) & 0xFFF) as i32;
        let rn = ((word >> 5) & 0x1F) as u8;
        let rt = (word & 0x1F) as u8;
        return Ok(Arm64Insn::Str64 {
            rt,
            rn,
            offset: imm12 * 8,
            base_is_sp: rn == 31,
        });
    }
    if (word & 0xFFC0_0000) == 0xF940_0000 {
        let imm12 = ((word >> 10) & 0xFFF) as i32;
        let rn = ((word >> 5) & 0x1F) as u8;
        let rt = (word & 0x1F) as u8;
        return Ok(Arm64Insn::Ldr64 {
            rt,
            rn,
            offset: imm12 * 8,
            base_is_sp: rn == 31,
        });
    }

    // 4. 64-bit GP `STP` / `LDP` (post-index, signed-offset, pre-index).
    if (word & 0xFE00_0000) == 0xA800_0000 {
        let mode_bits = (word >> 23) & 0x3;
        let mode = match mode_bits {
            1 => PairAddrMode::PostIndex,
            2 => PairAddrMode::SignedOffset,
            3 => PairAddrMode::PreIndex,
            _ => return Err(DecodeError::UnknownOpcode(word)),
        };
        let is_load = ((word >> 22) & 1) != 0;
        let raw_imm7 = ((word >> 15) & 0x7F) as i32;
        let simm7 = if (raw_imm7 & 0x40) != 0 {
            raw_imm7 - 128
        } else {
            raw_imm7
        };
        let offset = simm7 * 8;
        let rt2 = ((word >> 10) & 0x1F) as u8;
        let rn = ((word >> 5) & 0x1F) as u8;
        let rt1 = (word & 0x1F) as u8;
        let base_is_sp = rn == 31;
        return Ok(if is_load {
            Arm64Insn::Ldp64 {
                rt1,
                rt2,
                rn,
                offset,
                mode,
                base_is_sp,
            }
        } else {
            Arm64Insn::Stp64 {
                rt1,
                rt2,
                rn,
                offset,
                mode,
                base_is_sp,
            }
        });
    }

    // 5. 64-bit SIMD/FP `STP` / `LDP` (`d0..=d31`).
    if (word & 0xFE00_0000) == 0x6C00_0000 {
        let mode_bits = (word >> 23) & 0x3;
        let mode = match mode_bits {
            1 => PairAddrMode::PostIndex,
            2 => PairAddrMode::SignedOffset,
            3 => PairAddrMode::PreIndex,
            _ => return Err(DecodeError::UnknownOpcode(word)),
        };
        let is_load = ((word >> 22) & 1) != 0;
        let raw_imm7 = ((word >> 15) & 0x7F) as i32;
        let simm7 = if (raw_imm7 & 0x40) != 0 {
            raw_imm7 - 128
        } else {
            raw_imm7
        };
        let offset = simm7 * 8;
        let dt2 = ((word >> 10) & 0x1F) as u8;
        let rn = ((word >> 5) & 0x1F) as u8;
        let dt1 = (word & 0x1F) as u8;
        let base_is_sp = rn == 31;
        return Ok(if is_load {
            Arm64Insn::LdpD64 {
                dt1,
                dt2,
                rn,
                offset,
                mode,
                base_is_sp,
            }
        } else {
            Arm64Insn::StpD64 {
                dt1,
                dt2,
                rn,
                offset,
                mode,
                base_is_sp,
            }
        });
    }

    // 6. 64-bit `AND (immediate)`.
    if (word & 0xFF80_0000) == 0x9200_0000 {
        let n = (word >> 22) & 1;
        let immr = (word >> 16) & 0x3F;
        let imms = (word >> 10) & 0x3F;
        let rn = ((word >> 5) & 0x1F) as u8;
        let rd = (word & 0x1F) as u8;
        let Some(imm) = decode_bitmask_imm64(n, immr, imms) else {
            return Err(DecodeError::InvalidBitmaskImm(word));
        };
        return Ok(Arm64Insn::AndImm64 {
            dst: rd,
            src: rn,
            imm,
            dst_is_sp: rd == 31,
        });
    }

    // 7. `BLR Xn`.
    if (word & 0xFFFF_FC1F) == 0xD63F_0000 {
        let rn = ((word >> 5) & 0x1F) as u8;
        return Ok(Arm64Insn::Blr { rn });
    }

    // 8. `RET Xn`.
    if (word & 0xFFFF_FC1F) == 0xD65F_0000 {
        let rn = ((word >> 5) & 0x1F) as u8;
        return Ok(Arm64Insn::Ret { rn });
    }

    // 9. `BRK #imm16`.
    if (word & 0xFFE0_001F) == 0xD420_0000 {
        let imm = ((word >> 5) & 0xFFFF) as u16;
        return Ok(Arm64Insn::Brk { imm });
    }

    Err(DecodeError::UnknownOpcode(word))
}

/// Canonical instruction sequence of `_finch_context_switch` (25 instructions).
pub const CANONICAL_CONTEXT_SWITCH_INSNS: [Arm64Insn; 25] = [
    Arm64Insn::MovRegFromSp { dst: 2 },
    Arm64Insn::Str64 {
        rt: 2,
        rn: 0,
        offset: 0,
        base_is_sp: false,
    },
    Arm64Insn::Stp64 {
        rt1: 19,
        rt2: 20,
        rn: 0,
        offset: 8,
        mode: PairAddrMode::SignedOffset,
        base_is_sp: false,
    },
    Arm64Insn::Stp64 {
        rt1: 21,
        rt2: 22,
        rn: 0,
        offset: 24,
        mode: PairAddrMode::SignedOffset,
        base_is_sp: false,
    },
    Arm64Insn::Stp64 {
        rt1: 23,
        rt2: 24,
        rn: 0,
        offset: 40,
        mode: PairAddrMode::SignedOffset,
        base_is_sp: false,
    },
    Arm64Insn::Stp64 {
        rt1: 25,
        rt2: 26,
        rn: 0,
        offset: 56,
        mode: PairAddrMode::SignedOffset,
        base_is_sp: false,
    },
    Arm64Insn::Stp64 {
        rt1: 27,
        rt2: 28,
        rn: 0,
        offset: 72,
        mode: PairAddrMode::SignedOffset,
        base_is_sp: false,
    },
    Arm64Insn::Stp64 {
        rt1: 29,
        rt2: 30,
        rn: 0,
        offset: 88,
        mode: PairAddrMode::SignedOffset,
        base_is_sp: false,
    },
    Arm64Insn::StpD64 {
        dt1: 8,
        dt2: 9,
        rn: 0,
        offset: 104,
        mode: PairAddrMode::SignedOffset,
        base_is_sp: false,
    },
    Arm64Insn::StpD64 {
        dt1: 10,
        dt2: 11,
        rn: 0,
        offset: 120,
        mode: PairAddrMode::SignedOffset,
        base_is_sp: false,
    },
    Arm64Insn::StpD64 {
        dt1: 12,
        dt2: 13,
        rn: 0,
        offset: 136,
        mode: PairAddrMode::SignedOffset,
        base_is_sp: false,
    },
    Arm64Insn::StpD64 {
        dt1: 14,
        dt2: 15,
        rn: 0,
        offset: 152,
        mode: PairAddrMode::SignedOffset,
        base_is_sp: false,
    },
    Arm64Insn::Ldr64 {
        rt: 2,
        rn: 1,
        offset: 0,
        base_is_sp: false,
    },
    Arm64Insn::MovSpFromReg { src: 2 },
    Arm64Insn::Ldp64 {
        rt1: 19,
        rt2: 20,
        rn: 1,
        offset: 8,
        mode: PairAddrMode::SignedOffset,
        base_is_sp: false,
    },
    Arm64Insn::Ldp64 {
        rt1: 21,
        rt2: 22,
        rn: 1,
        offset: 24,
        mode: PairAddrMode::SignedOffset,
        base_is_sp: false,
    },
    Arm64Insn::Ldp64 {
        rt1: 23,
        rt2: 24,
        rn: 1,
        offset: 40,
        mode: PairAddrMode::SignedOffset,
        base_is_sp: false,
    },
    Arm64Insn::Ldp64 {
        rt1: 25,
        rt2: 26,
        rn: 1,
        offset: 56,
        mode: PairAddrMode::SignedOffset,
        base_is_sp: false,
    },
    Arm64Insn::Ldp64 {
        rt1: 27,
        rt2: 28,
        rn: 1,
        offset: 72,
        mode: PairAddrMode::SignedOffset,
        base_is_sp: false,
    },
    Arm64Insn::Ldp64 {
        rt1: 29,
        rt2: 30,
        rn: 1,
        offset: 88,
        mode: PairAddrMode::SignedOffset,
        base_is_sp: false,
    },
    Arm64Insn::LdpD64 {
        dt1: 8,
        dt2: 9,
        rn: 1,
        offset: 104,
        mode: PairAddrMode::SignedOffset,
        base_is_sp: false,
    },
    Arm64Insn::LdpD64 {
        dt1: 10,
        dt2: 11,
        rn: 1,
        offset: 120,
        mode: PairAddrMode::SignedOffset,
        base_is_sp: false,
    },
    Arm64Insn::LdpD64 {
        dt1: 12,
        dt2: 13,
        rn: 1,
        offset: 136,
        mode: PairAddrMode::SignedOffset,
        base_is_sp: false,
    },
    Arm64Insn::LdpD64 {
        dt1: 14,
        dt2: 15,
        rn: 1,
        offset: 152,
        mode: PairAddrMode::SignedOffset,
        base_is_sp: false,
    },
    Arm64Insn::Ret { rn: 30 },
];

/// Canonical instruction sequence of `_finch_task_trampoline` (3 instructions).
pub const CANONICAL_TASK_TRAMPOLINE_INSNS: [Arm64Insn; 3] = [
    Arm64Insn::MovReg { dst: 0, src: 20 },
    Arm64Insn::Blr { rn: 19 },
    Arm64Insn::Brk { imm: 1 },
];

/// Canonical instruction sequence of `_finch_call_on_stack` (12 instructions).
pub const CANONICAL_CALL_ON_STACK_INSNS: [Arm64Insn; 12] = [
    Arm64Insn::Stp64 {
        rt1: 29,
        rt2: 30,
        rn: 31,
        offset: -32,
        mode: PairAddrMode::PreIndex,
        base_is_sp: true,
    },
    Arm64Insn::Str64 {
        rt: 19,
        rn: 31,
        offset: 16,
        base_is_sp: true,
    },
    Arm64Insn::MovRegFromSp { dst: 29 },
    Arm64Insn::MovRegFromSp { dst: 19 },
    Arm64Insn::AndImm64 {
        dst: 0,
        src: 0,
        imm: !15u64,
        dst_is_sp: false,
    },
    Arm64Insn::MovSpFromReg { src: 0 },
    Arm64Insn::MovReg { dst: 0, src: 2 },
    Arm64Insn::Blr { rn: 1 },
    Arm64Insn::MovSpFromReg { src: 19 },
    Arm64Insn::Ldr64 {
        rt: 19,
        rn: 31,
        offset: 16,
        base_is_sp: true,
    },
    Arm64Insn::Ldp64 {
        rt1: 29,
        rt2: 30,
        rn: 31,
        offset: 32,
        mode: PairAddrMode::PostIndex,
        base_is_sp: true,
    },
    Arm64Insn::Ret { rn: 30 },
];

/// Full architectural register state of an AArch64 thread for operational verification.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Arm64CpuState {
    /// General-purpose registers `x0..=x30`.
    pub x: [u64; 31],
    /// Stack pointer (`sp`).
    pub sp: u64,
    /// Program counter (`pc`).
    pub pc: u64,
    /// SIMD/FP 64-bit registers `d0..=d31`.
    pub d: [u64; 32],
}

impl Arm64CpuState {
    /// Reads GP register `r` (`0..=30`), returning `0` for `XZR` (`31`).
    #[inline]
    pub fn read_x(&self, r: u8) -> u64 {
        if (r as usize) < 31 {
            self.x[r as usize]
        } else {
            0
        }
    }

    /// Writes GP register `r` (`0..=30`); writes to `XZR` (`31`) are discarded.
    #[inline]
    pub fn write_x(&mut self, r: u8, val: u64) {
        if (r as usize) < 31 {
            self.x[r as usize] = val;
        }
    }

    /// Reads 64-bit SIMD/FP register `d0..=d31`.
    #[inline]
    pub fn read_d(&self, r: u8) -> u64 {
        if (r as usize) < 32 {
            self.d[r as usize]
        } else {
            0
        }
    }

    /// Writes 64-bit SIMD/FP register `d0..=d31`.
    #[inline]
    pub fn write_d(&mut self, r: u8, val: u64) {
        if (r as usize) < 32 {
            self.d[r as usize] = val;
        }
    }
}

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

/// Outcome of stepping one decoded ARMv8-A instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepOutcome {
    /// Normal sequential instruction; `pc` advanced by 4.
    Continue,
    /// Indirect call `blr Xn` targeting `target`; `x30` set to `return_pc`.
    Call { target: u64, return_pc: u64 },
    /// Return instruction `ret Xn` jumping to `target`.
    Return { target: u64 },
    /// Software breakpoint trap `brk #imm`.
    Trap { imm: u16 },
}

fn checked_offset(base: u64, offset: i32) -> Result<u64, ExecFault> {
    if offset >= 0 {
        base.checked_add(offset as u64)
            .ok_or(ExecFault::AddressOverflow)
    } else {
        let mag = offset.unsigned_abs() as u64;
        base.checked_sub(mag).ok_or(ExecFault::AddressOverflow)
    }
}

/// Executes a single decoded [`Arm64Insn`] against `cpu` and `mem`.
pub fn step_arm64_insn<M: CheckedMemory>(
    cpu: &mut Arm64CpuState,
    mem: &mut M,
    insn: Arm64Insn,
) -> Result<StepOutcome, ExecFault> {
    let next_pc = cpu.pc.checked_add(4).ok_or(ExecFault::AddressOverflow)?;

    match insn {
        Arm64Insn::MovRegFromSp { dst } => {
            cpu.write_x(dst, cpu.sp);
            cpu.pc = next_pc;
            Ok(StepOutcome::Continue)
        }
        Arm64Insn::MovSpFromReg { src } => {
            cpu.sp = cpu.read_x(src);
            cpu.pc = next_pc;
            Ok(StepOutcome::Continue)
        }
        Arm64Insn::MovReg { dst, src } => {
            let v = cpu.read_x(src);
            cpu.write_x(dst, v);
            cpu.pc = next_pc;
            Ok(StepOutcome::Continue)
        }
        Arm64Insn::Str64 {
            rt,
            rn,
            offset,
            base_is_sp,
        } => {
            let base = if base_is_sp {
                if (cpu.sp & 15) != 0 {
                    return Err(ExecFault::UnalignedStackPointer(cpu.sp));
                }
                cpu.sp
            } else {
                cpu.read_x(rn)
            };
            let addr = checked_offset(base, offset)?;
            mem.write_u64(addr, cpu.read_x(rt))?;
            cpu.pc = next_pc;
            Ok(StepOutcome::Continue)
        }
        Arm64Insn::Ldr64 {
            rt,
            rn,
            offset,
            base_is_sp,
        } => {
            let base = if base_is_sp {
                if (cpu.sp & 15) != 0 {
                    return Err(ExecFault::UnalignedStackPointer(cpu.sp));
                }
                cpu.sp
            } else {
                cpu.read_x(rn)
            };
            let addr = checked_offset(base, offset)?;
            let val = mem.read_u64(addr)?;
            cpu.write_x(rt, val);
            cpu.pc = next_pc;
            Ok(StepOutcome::Continue)
        }
        Arm64Insn::Stp64 {
            rt1,
            rt2,
            rn,
            offset,
            mode,
            base_is_sp,
        } => {
            let base = if base_is_sp {
                if (cpu.sp & 15) != 0 {
                    return Err(ExecFault::UnalignedStackPointer(cpu.sp));
                }
                cpu.sp
            } else {
                cpu.read_x(rn)
            };
            let eff_addr = match mode {
                PairAddrMode::SignedOffset | PairAddrMode::PreIndex => {
                    checked_offset(base, offset)?
                }
                PairAddrMode::PostIndex => base,
            };
            let second_addr = eff_addr.checked_add(8).ok_or(ExecFault::AddressOverflow)?;
            mem.write_u64(eff_addr, cpu.read_x(rt1))?;
            mem.write_u64(second_addr, cpu.read_x(rt2))?;
            if matches!(mode, PairAddrMode::PreIndex | PairAddrMode::PostIndex) {
                let updated = checked_offset(base, offset)?;
                if base_is_sp {
                    cpu.sp = updated;
                } else {
                    cpu.write_x(rn, updated);
                }
            }
            cpu.pc = next_pc;
            Ok(StepOutcome::Continue)
        }
        Arm64Insn::Ldp64 {
            rt1,
            rt2,
            rn,
            offset,
            mode,
            base_is_sp,
        } => {
            let base = if base_is_sp {
                if (cpu.sp & 15) != 0 {
                    return Err(ExecFault::UnalignedStackPointer(cpu.sp));
                }
                cpu.sp
            } else {
                cpu.read_x(rn)
            };
            let eff_addr = match mode {
                PairAddrMode::SignedOffset | PairAddrMode::PreIndex => {
                    checked_offset(base, offset)?
                }
                PairAddrMode::PostIndex => base,
            };
            let second_addr = eff_addr.checked_add(8).ok_or(ExecFault::AddressOverflow)?;
            let v1 = mem.read_u64(eff_addr)?;
            let v2 = mem.read_u64(second_addr)?;
            cpu.write_x(rt1, v1);
            cpu.write_x(rt2, v2);
            if matches!(mode, PairAddrMode::PreIndex | PairAddrMode::PostIndex) {
                let updated = checked_offset(base, offset)?;
                if base_is_sp {
                    cpu.sp = updated;
                } else {
                    cpu.write_x(rn, updated);
                }
            }
            cpu.pc = next_pc;
            Ok(StepOutcome::Continue)
        }
        Arm64Insn::StpD64 {
            dt1,
            dt2,
            rn,
            offset,
            mode,
            base_is_sp,
        } => {
            let base = if base_is_sp {
                if (cpu.sp & 15) != 0 {
                    return Err(ExecFault::UnalignedStackPointer(cpu.sp));
                }
                cpu.sp
            } else {
                cpu.read_x(rn)
            };
            let eff_addr = match mode {
                PairAddrMode::SignedOffset | PairAddrMode::PreIndex => {
                    checked_offset(base, offset)?
                }
                PairAddrMode::PostIndex => base,
            };
            let second_addr = eff_addr.checked_add(8).ok_or(ExecFault::AddressOverflow)?;
            mem.write_u64(eff_addr, cpu.read_d(dt1))?;
            mem.write_u64(second_addr, cpu.read_d(dt2))?;
            if matches!(mode, PairAddrMode::PreIndex | PairAddrMode::PostIndex) {
                let updated = checked_offset(base, offset)?;
                if base_is_sp {
                    cpu.sp = updated;
                } else {
                    cpu.write_x(rn, updated);
                }
            }
            cpu.pc = next_pc;
            Ok(StepOutcome::Continue)
        }
        Arm64Insn::LdpD64 {
            dt1,
            dt2,
            rn,
            offset,
            mode,
            base_is_sp,
        } => {
            let base = if base_is_sp {
                if (cpu.sp & 15) != 0 {
                    return Err(ExecFault::UnalignedStackPointer(cpu.sp));
                }
                cpu.sp
            } else {
                cpu.read_x(rn)
            };
            let eff_addr = match mode {
                PairAddrMode::SignedOffset | PairAddrMode::PreIndex => {
                    checked_offset(base, offset)?
                }
                PairAddrMode::PostIndex => base,
            };
            let second_addr = eff_addr.checked_add(8).ok_or(ExecFault::AddressOverflow)?;
            let v1 = mem.read_u64(eff_addr)?;
            let v2 = mem.read_u64(second_addr)?;
            cpu.write_d(dt1, v1);
            cpu.write_d(dt2, v2);
            if matches!(mode, PairAddrMode::PreIndex | PairAddrMode::PostIndex) {
                let updated = checked_offset(base, offset)?;
                if base_is_sp {
                    cpu.sp = updated;
                } else {
                    cpu.write_x(rn, updated);
                }
            }
            cpu.pc = next_pc;
            Ok(StepOutcome::Continue)
        }
        Arm64Insn::AndImm64 {
            dst,
            src,
            imm,
            dst_is_sp,
        } => {
            let val = cpu.read_x(src) & imm;
            if dst_is_sp {
                cpu.sp = val;
            } else {
                cpu.write_x(dst, val);
            }
            cpu.pc = next_pc;
            Ok(StepOutcome::Continue)
        }
        Arm64Insn::Blr { rn } => {
            let target = cpu.read_x(rn);
            cpu.write_x(30, next_pc);
            cpu.pc = target;
            Ok(StepOutcome::Call {
                target,
                return_pc: next_pc,
            })
        }
        Arm64Insn::Ret { rn } => {
            let target = cpu.read_x(rn);
            cpu.pc = target;
            Ok(StepOutcome::Return { target })
        }
        Arm64Insn::Brk { imm } => Ok(StepOutcome::Trap { imm }),
    }
}

/// Terminal event of executing a linear AArch64 assembly routine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecExit {
    /// Routine returned via `ret` to `target`.
    Returned { target: u64 },
    /// Routine trapped via `brk #imm`.
    Trapped { imm: u16 },
}

/// Executes `insns` starting at index 0 (`base_pc`), invoking `on_call` whenever `blr` runs.
///
/// If `on_call` returns `Ok(true)`, execution resumes at `return_pc` (modeling a returning callee);
/// if `on_call` returns `Ok(false)`, execution stops with `ExecExit::Returned { target }`.
pub fn run_arm64_routine<M, F>(
    insns: &[Arm64Insn],
    base_pc: u64,
    cpu: &mut Arm64CpuState,
    mem: &mut M,
    mut on_call: F,
) -> Result<ExecExit, ExecFault>
where
    M: CheckedMemory,
    F: FnMut(u64, &mut Arm64CpuState, &mut M) -> Result<bool, ExecFault>,
{
    cpu.pc = base_pc;
    let mut idx = 0usize;
    let mut steps = 0usize;
    let max_steps = insns.len().saturating_add(4);

    while idx < insns.len() {
        if steps >= max_steps {
            return Err(ExecFault::StepLimitExceeded);
        }
        steps += 1;
        match step_arm64_insn(cpu, mem, insns[idx])? {
            StepOutcome::Continue => {
                idx += 1;
            }
            StepOutcome::Call { target, return_pc } => {
                let returned = on_call(target, cpu, mem)?;
                if returned {
                    cpu.pc = return_pc;
                    idx += 1;
                } else {
                    return Ok(ExecExit::Returned { target });
                }
            }
            StepOutcome::Return { target } => {
                return Ok(ExecExit::Returned { target });
            }
            StepOutcome::Trap { imm } => {
                return Ok(ExecExit::Trapped { imm });
            }
        }
    }

    Err(ExecFault::FellOffEnd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitmask_imm64_decodes_neg16_alignment_mask() {
        // `and x0, x0, #-16` encodes N=1, immr=60, imms=59 => 0xFFFF_FFFF_FFFF_FFF0
        let decoded = decode_bitmask_imm64(1, 60, 59);
        assert_eq!(decoded, Some(!15u64));
    }

    #[cfg(all(
        any(target_os = "macos", target_os = "linux"),
        target_arch = "aarch64",
        not(miri)
    ))]
    #[test]
    fn live_assembled_aarch64_opcodes_match_canonical_sequences_1_to_1() {
        use crate::sched::context_aarch64::{
            finch_call_on_stack, finch_context_switch, finch_task_trampoline,
        };

        fn verify_symbol(fn_addr: *const (), expected: &[Arm64Insn], name: &str) {
            let code_ptr = fn_addr.cast::<u32>();
            for (i, &exp) in expected.iter().enumerate() {
                // SAFETY: Reading the immutable machine-code words of our own statically
                // assembled `global_asm!` routine in `(__TEXT,__text)`.
                let word = unsafe { core::ptr::read_volatile(code_ptr.add(i)) };
                let decoded = decode_arm64_insn(word).unwrap_or_else(|e| {
                    panic!("{name}[{i}] word={word:#010x} failed to decode: {e:?}")
                });
                assert_eq!(
                    decoded, exp,
                    "{name}[{i}] (word={word:#010x}) diverged from canonical verified instruction"
                );
            }
        }

        verify_symbol(
            finch_context_switch as *const (),
            &CANONICAL_CONTEXT_SWITCH_INSNS,
            "_finch_context_switch",
        );
        verify_symbol(
            finch_task_trampoline as *const (),
            &CANONICAL_TASK_TRAMPOLINE_INSNS,
            "_finch_task_trampoline",
        );
        verify_symbol(
            finch_call_on_stack as *const (),
            &CANONICAL_CALL_ON_STACK_INSNS,
            "_finch_call_on_stack",
        );
    }
}
