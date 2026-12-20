//! Exact Linux ELF symbol bodies. `scripts/verify-x64-asm.sh` checks
//! the assembler output byte for byte. Keep alignment padding outside the symbols.

#[rustfmt::skip]
pub(super) const CONTEXT_SWITCH: &[u8] = &[
    0x48, 0x89, 0x27,
    0x48, 0x89, 0x5f, 0x08,
    0x48, 0x89, 0x6f, 0x10,
    0x4c, 0x89, 0x67, 0x18,
    0x4c, 0x89, 0x6f, 0x20,
    0x4c, 0x89, 0x77, 0x28,
    0x4c, 0x89, 0x7f, 0x30,
    0x48, 0x8d, 0x05, 0x32, 0x00, 0x00, 0x00,
    0x48, 0x89, 0x47, 0x38,
    0x0f, 0xae, 0x5f, 0x40,
    0xd9, 0x7f, 0x44,
    0xdb, 0xe2,
    0xd9, 0x6e, 0x44,
    0x0f, 0xae, 0x56, 0x40,
    0x48, 0x8b, 0x5e, 0x08,
    0x48, 0x8b, 0x6e, 0x10,
    0x4c, 0x8b, 0x66, 0x18,
    0x4c, 0x8b, 0x6e, 0x20,
    0x4c, 0x8b, 0x76, 0x28,
    0x4c, 0x8b, 0x7e, 0x30,
    0x48, 0x8b, 0x26,
    0xff, 0x66, 0x38,
    0xf3, 0x0f, 0x1e, 0xfa,
    0xc3,
];

#[rustfmt::skip]
pub(super) const TASK_TRAMPOLINE: &[u8] = &[
    0xf3, 0x0f, 0x1e, 0xfa,
    0x4c, 0x89, 0xef,
    0x41, 0xff, 0xd4,
    0x0f, 0x0b,
];

#[rustfmt::skip]
pub(super) const CALL_ON_STACK: &[u8] = &[
    0x55,
    0x48, 0x89, 0xe5,
    0x48, 0x89, 0xfc,
    0x48, 0x83, 0xe4, 0xf0,
    0x48, 0x89, 0xd7,
    0xff, 0xd6,
    0x48, 0x89, 0xec,
    0x5d,
    0xc3,
];
use super::asm_memory::{CheckedMemory, ExecFault};

pub(crate) const RAX: usize = 0;
pub(crate) const RDX: usize = 2;
pub(crate) const RBX: usize = 3;
pub(crate) const RSP: usize = 4;
pub(crate) const RBP: usize = 5;
pub(crate) const RSI: usize = 6;
pub(crate) const RDI: usize = 7;
pub(crate) const R12: usize = 12;
pub(crate) const R13: usize = 13;

#[derive(Clone, Copy)]
pub(crate) enum Routine {
    Switch,
    Trampoline,
    Native,
}

impl Routine {
    fn code(self) -> &'static [u8] {
        match self {
            Self::Switch => CONTEXT_SWITCH,
            Self::Trampoline => TASK_TRAMPOLINE,
            Self::Native => CALL_ON_STACK,
        }
    }
}

/// Only the addressing modes in the three routines are legal. In particular,
/// memory operands refer to the two context pointers, with no scaled index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Address {
    base: usize,
    displacement: i8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Store(Address, usize),
    Load(usize, Address),
    Mov(usize, usize),
    LeaRip(i32),
    StoreMxcsr(Address),
    StoreControl(Address),
    ClearExceptions,
    LoadControl(Address),
    LoadMxcsr(Address),
    Jump(Address),
    EndBranch,
    Ret,
    Call(usize),
    Trap,
    PushFrame,
    PopFrame,
    AlignStack,
}

// Decode the length from the bytes too. A bad displacement, instruction
// boundary or REX prefix must not silently become the intended instruction.
fn decode(code: &[u8]) -> Option<(Op, usize)> {
    use Op::*;
    Some(match *code {
        [rex @ (0x48 | 0x4c), opcode @ (0x89 | 0x8b), m, ..] => {
            let reg = usize::from((m >> 3) & 7 | ((rex & 4) << 1));
            let rm = usize::from(m & 7);
            if m >> 6 == 3 {
                (
                    if opcode == 0x89 {
                        Mov(rm, reg)
                    } else {
                        Mov(reg, rm)
                    },
                    3,
                )
            } else {
                let (address, extra) = address(m, code.get(3..)?)?;
                (
                    if opcode == 0x89 {
                        Store(address, reg)
                    } else {
                        Load(reg, address)
                    },
                    3 + extra,
                )
            }
        }
        [0x48, 0x8d, 0x05, a, b, c, d, ..] => (LeaRip(i32::from_le_bytes([a, b, c, d])), 7),
        [0x0f, 0xae, m, ..] => {
            let (addr, extra) = address(m, code.get(3..)?)?;
            let instr = match (m >> 3) & 7 {
                2 => LoadMxcsr(addr),
                3 => StoreMxcsr(addr),
                _ => return None,
            };
            (instr, 3 + extra)
        }
        [0xd9, m, ..] => {
            let (addr, extra) = address(m, code.get(2..)?)?;
            let instr = match (m >> 3) & 7 {
                5 => LoadControl(addr),
                7 => StoreControl(addr),
                _ => return None,
            };
            (instr, 2 + extra)
        }
        [0xdb, 0xe2, ..] => (ClearExceptions, 2),
        [0xff, m, ..] if (m >> 3) & 7 == 4 => {
            let (addr, extra) = address(m, code.get(2..)?)?;
            (Jump(addr), 2 + extra)
        }
        [0x41, 0xff, m @ 0xd0..=0xd7, ..] => (Call(8 + usize::from(m & 7)), 3),
        [0xff, m @ 0xd0..=0xd7, ..] => (Call(usize::from(m & 7)), 2),
        [0xf3, 0x0f, 0x1e, 0xfa, ..] => (EndBranch, 4),
        [0x48, 0x83, 0xe4, 0xf0, ..] => (AlignStack, 4),
        [0x55, ..] => (PushFrame, 1),
        [0x5d, ..] => (PopFrame, 1),
        [0xc3, ..] => (Ret, 1),
        [0x0f, 0x0b, ..] => (Trap, 2),
        _ => return None,
    })
}

fn address(modrm: u8, tail: &[u8]) -> Option<(Address, usize)> {
    let base = usize::from(modrm & 7);
    if !matches!(base, RDI | RSI) {
        return None;
    }
    let (displacement, size) = match modrm >> 6 {
        0 => (0, 0),
        1 => (*tail.first()? as i8, 1),
        _ => return None,
    };
    Some((Address { base, displacement }, size))
}
/// A call ends a segment. The proof supplies an ABI-conforming callee before
/// resuming at the return address the instruction actually pushed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Exit {
    Jump(u64),
    Call(u64),
    Return(u64),
    Trap,
}

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Cpu {
    pub(crate) gp: [u64; 16],
    pub(crate) mxcsr: u32,
    pub(crate) control: u16,
    /// The x87 exception flags cleared by `fnclex`. The x87 data stack and
    /// arithmetic flags are caller-saved and never read by these routines.
    pub(crate) exceptions: u8,
}

impl Cpu {
    fn effective(&self, a: Address) -> Result<u64, ExecFault> {
        self.gp[a.base]
            .checked_add_signed(i64::from(a.displacement))
            .ok_or(ExecFault::AddressOverflow)
    }

    fn push(&mut self, memory: &mut impl CheckedMemory, value: u64) -> Result<(), ExecFault> {
        let addr = self.gp[RSP]
            .checked_sub(8)
            .ok_or(ExecFault::AddressOverflow)?;
        memory.write_u64(addr, value)?;
        self.gp[RSP] = addr;
        Ok(())
    }

    pub(crate) fn pop(&mut self, memory: &impl CheckedMemory) -> Result<u64, ExecFault> {
        let addr = self.gp[RSP];
        let value = memory.read_u64(addr)?;
        self.gp[RSP] = addr.checked_add(8).ok_or(ExecFault::AddressOverflow)?;
        Ok(value)
    }

    /// Run a straight-line segment until the first transfer of control. No
    /// branch is followed implicitly, so a bad target is visible to the proof.
    pub(crate) fn run(
        &mut self,
        routine: Routine,
        base: u64,
        mut offset: usize,
        mem: &mut impl CheckedMemory,
    ) -> Result<Exit, ExecFault> {
        let code = routine.code();
        while offset < code.len() {
            let (instruction, size) =
                decode(&code[offset..]).ok_or(ExecFault::InvalidInstruction(offset))?;
            offset += size;
            let next = base
                .checked_add(offset as u64)
                .ok_or(ExecFault::AddressOverflow)?;
            use Op::*;
            match instruction {
                Store(dest, src) => mem.write_u64(self.effective(dest)?, self.gp[src])?,
                Load(dest, src) => self.gp[dest] = mem.read_u64(self.effective(src)?)?,
                Mov(dest, src) => self.gp[dest] = self.gp[src],
                LeaRip(disp) => {
                    self.gp[RAX] = next
                        .checked_add_signed(i64::from(disp))
                        .ok_or(ExecFault::AddressOverflow)?
                }
                StoreMxcsr(a) => store_field(mem, self.effective(a)?, 4, u64::from(self.mxcsr))?,
                StoreControl(a) => {
                    store_field(mem, self.effective(a)?, 2, u64::from(self.control))?
                }
                ClearExceptions => self.exceptions = 0,
                LoadControl(a) => self.control = load_field(mem, self.effective(a)?, 2)? as u16,
                LoadMxcsr(a) => {
                    self.mxcsr = load_field(mem, self.effective(a)?, 4)? as u32;
                    if self.mxcsr >> 16 != 0 {
                        return Err(ExecFault::ReservedMxcsr);
                    }
                }
                Jump(a) => return Ok(Exit::Jump(mem.read_u64(self.effective(a)?)?)),
                EndBranch => {}
                Ret => return Ok(Exit::Return(self.pop(mem)?)),
                Call(reg) => {
                    let callee = self.gp[reg];
                    if self.gp[RSP] & 15 != 0 {
                        return Err(ExecFault::UnalignedStackPointer(self.gp[RSP]));
                    }
                    self.push(mem, next)?;
                    return Ok(Exit::Call(callee));
                }
                Trap => return Ok(Exit::Trap),
                PushFrame => self.push(mem, self.gp[RBP])?,
                PopFrame => self.gp[RBP] = self.pop(mem)?,
                AlignStack => self.gp[RSP] &= !15,
            }
        }
        Err(ExecFault::FellOffEnd)
    }
}

// The FP controls share a word with two reserved bytes. Enforce natural
// alignment and little-endian partial stores without disturbing adjacent bytes.
fn field(addr: u64, width: u64) -> Result<(u64, u64), ExecFault> {
    if !addr.is_multiple_of(width) {
        return Err(ExecFault::UnalignedAccess(addr));
    }
    Ok(((addr & 7) * 8, (1u64 << (width * 8)) - 1))
}

fn load_field(mem: &impl CheckedMemory, addr: u64, width: u64) -> Result<u64, ExecFault> {
    let (shift, mask) = field(addr, width)?;
    Ok((mem.read_u64(addr & !7)? >> shift) & mask)
}

fn store_field(
    mem: &mut impl CheckedMemory,
    addr: u64,
    width: u64,
    value: u64,
) -> Result<(), ExecFault> {
    let (shift, mask) = field(addr, width)?;
    let word = mem.read_u64(addr & !7)?;
    mem.write_u64(
        addr & !7,
        (word & !(mask << shift)) | ((value & mask) << shift),
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::sched::asm_memory::CheckedRegion;

    #[test]
    fn every_instruction_decodes_and_every_truncated_prefix_fails() {
        for (routine, count) in [
            (Routine::Switch, 24),
            (Routine::Trampoline, 4),
            (Routine::Native, 9),
        ] {
            let mut bytes = routine.code();
            for _ in 0..count {
                let (_, len) = decode(bytes).expect("instruction");
                for cut in 0..len {
                    assert_eq!(decode(&bytes[..cut]), None);
                }
                bytes = &bytes[len..];
            }
            assert!(bytes.is_empty());
        }
        assert_eq!(decode(&[0x48, 0x89, 0x24]), None); // unsupported indexed address
        assert_eq!(decode(&[0x90]), None);
        assert_eq!(decode(&CONTEXT_SWITCH[84..]), Some((Op::EndBranch, 4)));
        assert_eq!(decode(TASK_TRAMPOLINE), Some((Op::EndBranch, 4)));
    }

    #[test]
    fn switch_saves_distinct_registers_without_touching_the_reserved_bytes() {
        use crate::sched::asm_memory::TwoRegionMemory;
        let mut mem = TwoRegionMemory::<10, 10> {
            a: CheckedRegion::new(0x1000, true),
            b: CheckedRegion::new(0x2000, false),
        };
        mem.a.words.fill(u64::MAX);
        mem.b.words = [0x9008, 1, 2, 3, 4, 5, 6, 0xa054, 0x037f_0000_1f80, 0];
        let mut cpu = Cpu {
            mxcsr: 0x3f80,
            control: 0x077f,
            exceptions: 3,
            ..Cpu::default()
        };
        cpu.gp[RSI] = mem.b.base;
        cpu.gp[RDI] = mem.a.base;
        let regs = [RSP, RBX, RBP, R12, R13, 14, 15];
        for (r, n) in regs.into_iter().zip([0x8008, 11, 12, 13, 14, 15, 16]) {
            cpu.gp[r] = n;
        }
        assert_eq!(
            cpu.run(Routine::Switch, 0xa000, 0, &mut mem),
            Ok(Exit::Jump(0xa054))
        );
        assert_eq!(
            mem.a.words,
            [
                0x8008,
                11,
                12,
                13,
                14,
                15,
                16,
                0xa054,
                0xffff_077f_0000_3f80,
                u64::MAX
            ]
        );
        assert_eq!(regs.map(|r| cpu.gp[r]), [0x9008, 1, 2, 3, 4, 5, 6]);
        assert_eq!(
            (cpu.mxcsr, cpu.control, cpu.exceptions),
            (0x1f80, 0x037f, 0)
        );
    }

    #[test]
    fn native_thunk_returns_on_the_original_stack() {
        use crate::sched::asm_memory::TwoRegionMemory;
        let mut mem = TwoRegionMemory::<2, 1> {
            a: CheckedRegion::new(0x1000, true),
            b: CheckedRegion::new(0x2ff8, true),
        };
        mem.a.words[1] = 0x1234;
        let mut cpu = Cpu::default();
        cpu.gp[RSP] = 0x1008;
        cpu.gp[RBP] = 0x5678;
        cpu.gp[RDI] = 0x300f;
        cpu.gp[RSI] = 0x5000;
        cpu.gp[RDX] = 0x1122;
        assert_eq!(
            cpu.run(Routine::Native, 0x4000, 0, &mut mem),
            Ok(Exit::Call(0x5000))
        );
        assert_eq!(cpu.gp[RDI], 0x1122);
        assert_eq!(cpu.gp[RSP], 0x2ff8);
        assert_eq!(cpu.pop(&mem), Ok(0x4010));
        cpu.gp[RAX] = 42;
        assert_eq!(
            cpu.run(Routine::Native, 0x4000, 16, &mut mem),
            Ok(Exit::Return(0x1234))
        );
        assert_eq!(
            (cpu.gp[RSP], cpu.gp[RBP], cpu.gp[RAX]),
            (0x1010, 0x5678, 42)
        );
    }

    #[test]
    fn reject_misaligned_stacks_and_out_of_bounds_or_read_only_stores() {
        let mut stack = CheckedRegion::<1>::new(0x1ff8, false);
        let mut cpu = Cpu::default();
        let mut run = |cpu: &mut Cpu| cpu.run(Routine::Trampoline, 0x1000, 0, &mut stack);
        cpu.gp[RSP] = 0x2008;
        assert_eq!(run(&mut cpu), Err(ExecFault::UnalignedStackPointer(0x2008)));
        cpu.gp[RSP] = 0x2000;
        assert_eq!(run(&mut cpu), Err(ExecFault::ReadOnlyWrite(0x1ff8)));
        cpu.gp[RSP] = 0x2010;
        assert_eq!(run(&mut cpu), Err(ExecFault::OutOfBounds(0x2008)));
    }
}
