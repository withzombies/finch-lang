//! Put the stack check *before* a native body allocates its frame.
//!
//! A MIR local-size estimate misses spills, outgoing arguments and saved
//! registers. Compile first and read Cranelift's final frame layout. A
//! bounded call tree can run in the caller's reserve. All other Finch entries
//! keep their declared signature and check the measured size first.
//!
//! A [`Job`] has all that a thread needs for one function. Its result names the
//! functions that it adds by their [`Part`], because only the object file
//! gives them numbers.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use cranelift_codegen::binemit::Reloc;
use cranelift_codegen::ir::{ExternalName, InstructionData, Signature};
use cranelift_codegen::isa::{OwnedTargetIsa, TargetIsa};
use cranelift_codegen::{Context, FinalizedMachReloc as MachReloc, verify_function};
use cranelift_module::{FuncId, ModuleReloc, ModuleRelocTarget};
use finch_abi::{status::STACK_ENTRY_RESERVE, symbols};
use finch_diagnostics::FileId;
use finch_mir::{MirCallee, MirModule, TerminatorKind};

use super::code_module::FUNCTIONS;
use super::debug;
use super::emit::CallSites;
use super::report::Report;
use super::traps::TrapTable;
use super::workers;
use crate::error::CodegenError;
use entry::checked_entry;

mod entry;
#[cfg(test)]
mod tests;

pub(super) use entry::runtime_function;

fn error(e: impl std::fmt::Display) -> CodegenError {
    CodegenError::Module(e.to_string())
}

/// Both supported ABIs reserve at most two extra words for linkage
/// (saved FP and LR on arm64, saved rbp and the call return PC on x64).
/// Finch uses normal calls, never Cranelift's callee-pop tail convention.
fn frame_size(ctx: &Context) -> Result<usize, CodegenError> {
    let layout = ctx
        .compiled_code()
        .and_then(|code| code.buffer.frame_layout())
        .ok_or_else(|| error("missing machine frame layout"))?;
    Ok(layout.frame_to_fp_offset as usize + 16)
}

/// Lower callees first so a caller can reuse their measured stack
/// bounds. Missing, indirect and cyclic dependencies retain a check.
/// Keep the walk iterative for long chains of forwarding functions.
pub(super) fn callee_first(mir: &MirModule) -> Vec<usize> {
    let mut seen = vec![false; mir.functions.len()];
    let mut order = Vec::with_capacity(seen.len());
    let mut pending = Vec::new();
    for root in 0..seen.len() {
        pending.push((root, false));
        while let Some((index, returning)) = pending.pop() {
            if returning {
                order.push(index);
                continue;
            }
            if std::mem::replace(&mut seen[index], true) {
                continue;
            }
            pending.push((index, true));
            for block in &mir.functions[index].blocks {
                if let Some(term) = &block.terminator
                    && let TerminatorKind::Call {
                        callee: MirCallee::Direct(target),
                        ..
                    } = &term.kind
                    && seen.get(target.index()) == Some(&false)
                {
                    pending.push((target.index(), false));
                }
            }
        }
    }
    order
}

/// A function of a compiled body. The order is that of their declarations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Part {
    /// The function that others call. It has the body if it needs no check.
    Entry,
    /// The body behind a checked entry.
    Body,
    /// [`symbols::RT_STACK_REMAINING`].
    Room,
    /// [`symbols::RT_STACK_CALL`].
    Grow,
    /// Calls the body on a new stack.
    Adapter,
    /// [`symbols::RT_STACK_STOPS`].
    Stops,
}

impl Part {
    /// For names in generated code, beside those of functions and data.
    pub(super) const NAMESPACE: u32 = 2;
    pub(super) const ALL: [Self; 6] = [
        Self::Entry,
        Self::Body,
        Self::Room,
        Self::Grow,
        Self::Adapter,
        Self::Stops,
    ];
}

/// The return addresses in a checked entry.
#[derive(Default)]
pub(super) struct EntryCalls {
    pub(super) all: Vec<u32>,
    /// Where it resumes after its stack has grown.
    pub(super) growth: Option<u32>,
    /// Where the body returns to on a new stack, in the [`Part::Adapter`].
    pub(super) new_stack: Option<u32>,
}

/// What a function and all that it calls need of the stack. It is empty until
/// the function has been compiled. Without a bound its entry has a check.
pub(super) type Bound = Arc<OnceLock<Option<usize>>>;

/// Sets the bound in any case, since other threads may wait for it.
pub(super) struct Promise(pub(super) Bound);

impl Drop for Promise {
    fn drop(&mut self) {
        self.0.get_or_init(|| None);
    }
}

/// What a caller may know about a function.
pub(super) enum Callee {
    /// One of the [`LEAVES`].
    Leaf,
    /// It was defined before the caller, so its job starts before too.
    Defined(Bound),
    Unknown,
}

/// What to run instead of a body whose task has to stop.
pub(super) struct Stop {
    pub(super) index: u32,
    pub(super) signature: Signature,
    pub(super) colocated: bool,
}

/// A function to compile.
pub(super) struct Body<'a> {
    pub(super) id: FuncId,
    pub(super) symbol: String,
    pub(super) ctx: Context,
    pub(super) stop: Option<Stop>,
    /// Its bound can depend on its callees. Without this it has one only if it
    /// calls no function of the object file.
    pub(super) measured: bool,
    pub(super) report: Report<'a>,
}

pub(super) struct Job<'a> {
    pub(super) isa: OwnedTargetIsa,
    pub(super) body: Body<'a>,
    pub(super) callees: HashMap<u32, Callee>,
    pub(super) bound: Promise,
}

pub(super) struct Code {
    pub(super) align: u64,
    pub(super) bytes: Vec<u8>,
    pub(super) relocs: Vec<ModuleReloc>,
}

/// What the object file needs to declare a checked entry.
pub(super) struct Checked {
    pub(super) body: Signature,
    pub(super) adapter: Signature,
    pub(super) stops: bool,
}

pub(super) struct Compiled {
    /// The part with the instructions of the body.
    pub(super) body: Part,
    pub(super) code: Vec<(Part, Code)>,
    pub(super) checked: Option<Checked>,
    pub(super) traps: TrapTable<Part>,
    pub(super) debug: Option<(FileId, debug::Function)>,
    pub(super) passed: Vec<CallSites<Part>>,
}

impl workers::Job for Job<'_> {
    type Output = Result<Compiled, CodegenError>;

    fn run(mut self) -> Self::Output {
        let isa = Arc::clone(&self.isa);
        let (mut compiled, entry) = self.compile(&*isa)?;
        let Body { ctx, report, .. } = &self.body;
        report.make(&mut compiled, ctx, entry.as_ref(), &*isa);
        Ok(compiled)
    }
}

impl Job<'_> {
    fn compile(
        &mut self,
        isa: &dyn TargetIsa,
    ) -> Result<(Compiled, Option<EntryCalls>), CodegenError> {
        let ctx = &mut self.body.ctx;
        verify_function(&ctx.func, isa).map_err(|err| CodegenError::ClifVerify {
            symbol: self.body.symbol.clone(),
            details: err.to_string(),
            clif: ctx.func.display().to_string(),
        })?;
        ctx.compile(isa, &mut Default::default())
            .map_err(|e| error(e.inner))?;
        let bytes = frame_size(ctx)?;
        let total = total_size(&self.callees, ctx, bytes);
        self.bound.0.get_or_init(|| total);
        let body = match total {
            Some(_) => Part::Entry,
            None => Part::Body,
        };
        let mut compiled = Compiled {
            body,
            code: vec![(body, code_of(ctx)?)],
            checked: None,
            traps: TrapTable::default(),
            debug: None,
            passed: Vec::new(),
        };
        if total.is_some() {
            return Ok((compiled, None));
        }
        let stop = self.body.stop.take();
        let entry = checked_entry(isa, &mut compiled, stop, &ctx.func.signature, bytes)?;
        Ok((compiled, Some(entry)))
    }
}

/// The relocations of the object backend, with our names for functions. The
/// choice of the function is made after register allocation, so keep the
/// measured machine code instead of compiling it again. Finch emits its DWARF
/// separately.
fn code_of(ctx: &Context) -> Result<Code, CodegenError> {
    let code = ctx
        .compiled_code()
        .ok_or_else(|| error("missing compiled body"))?;
    let buffer = &code.buffer;
    Ok(Code {
        align: u64::from(buffer.alignment),
        bytes: buffer.data().to_vec(),
        relocs: buffer.relocs().iter().map(|r| named(r, ctx)).collect(),
    })
}

/// A relocation with the target that the generated code names. The object file
/// replaces the function in a reference to a place in the code itself.
pub(super) fn named(reloc: &MachReloc, ctx: &Context) -> ModuleReloc {
    ModuleReloc::from_mach_reloc(reloc, &ctx.func, FuncId::from_u32(0))
}

/// Account for every machine call, including ones introduced by the
/// backend. On arm64 the BL relocation occupies the last four bytes
/// before the return PC. On x64 this is the displacement of CALL rel32.
/// Runtime routines are called through a register. All other forms,
/// including indirect calls, need a guard.
fn total_size(callees: &HashMap<u32, Callee>, ctx: &Context, frame: usize) -> Option<usize> {
    let code = ctx.compiled_code()?;
    let mut direct = code.buffer.relocs().iter().filter(|r| {
        matches!(
            r.kind,
            Reloc::Arm64Call | Reloc::X86CallPCRel4 | Reloc::X86CallPLTRel4
        )
    });
    let mut direct = direct.by_ref().peekable();
    let (mut inside, mut other) = (Vec::new(), false);
    for call in code.buffer.call_sites() {
        let here = |reloc: &&MachReloc| reloc.offset.checked_add(4) == Some(call.ret_addr);
        let Some(reloc) = direct.next_if(here) else {
            other = true;
            continue;
        };
        let displacement = if reloc.kind == Reloc::Arm64Call {
            0
        } else {
            -4
        };
        if reloc.addend != displacement {
            return None;
        }
        let target = named(reloc, ctx);
        let ModuleRelocTarget::User {
            namespace: FUNCTIONS,
            index,
        } = target.name
        else {
            return None;
        };
        let Some(Callee::Defined(bound)) = callees.get(&index) else {
            return None;
        };
        inside.push(bound);
    }
    if direct.next().is_some() || (other && !calls_only_leaves(callees, ctx)) {
        return None;
    }
    // Another thread may still compile these.
    let mut deepest = 0;
    for bound in inside {
        deepest = deepest.max((*bound.wait())?);
    }
    let total = frame.checked_add(deepest)?;
    (total <= STACK_ENTRY_RESERVE).then_some(total)
}

/// Routines that never run Finch code, neither a callback nor a `Drop`. A
/// bounded function can call them without a check: the runtime keeps 32 KiB
/// for its own frames below the space for a bounded call tree. With a routine
/// that calls back, two such functions could call each other without end.
pub(super) const LEAVES: [&str; 3] = [
    symbols::RT_ARRAY_GET,
    symbols::RT_STRING_BYTE_AT,
    symbols::RT_RC_INC,
];

/// Whether each call through a register is to one of the [`LEAVES`]. The
/// machine code no longer shows the target, so look at all of the calls that
/// the function makes and at those that the backend added.
fn calls_only_leaves(callees: &HashMap<u32, Callee>, ctx: &Context) -> bool {
    let Some(code) = ctx.compiled_code() else {
        return false;
    };
    let func = &ctx.func;
    let added = code.buffer.relocs().iter().any(|reloc| {
        let target = named(reloc, ctx).name;
        matches!(target, ModuleRelocTarget::LibCall(_))
    });
    let mut insts = func
        .layout
        .blocks()
        .flat_map(|b| func.layout.block_insts(b));
    !added
        && insts.all(|inst| match func.dfg.insts[inst] {
            InstructionData::Call { func_ref, .. } => {
                let callee = &func.dfg.ext_funcs[func_ref];
                let ExternalName::User(name) = callee.name else {
                    return false;
                };
                let index = func.params.user_named_funcs()[name].index;
                // The loop above has measured the calls inside the module.
                callee.colocated || matches!(callees.get(&index), Some(Callee::Leaf))
            }
            data => !data.opcode().is_call(),
        })
}
