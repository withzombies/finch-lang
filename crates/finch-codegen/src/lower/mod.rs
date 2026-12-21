//! MIR-to-Cranelift lowering orchestrator (`mod.rs`, `func.rs`, `rvalue.rs`, `stmt.rs`, `term.rs`).
//!
//! Declaration order fixes symbol ids before deterministic callee-first lowering.
//! 1. Declare all MIR functions, runtime imports, foreign imports, and static
//!    descriptors (`TypeDesc`, `WitnessTable`, closure envs, `ElemOps`) upfront.
//! 2. Lower each `MirFunction` with `FunctionBuilder`, verify its CLIF IR with
//!    `cranelift_codegen::verify_function`, and call `define_function`.
//! 3. Optionally emit the C `main` entry point and trampoline.

mod actor;
mod builtins;
mod captures;
mod debug;
pub(crate) mod emit;
pub mod func;
mod rust_bridge;
pub mod rvalue;
mod stack;
pub mod stmt;
pub mod term;
mod traps;

use std::collections::{HashMap, HashSet};

use cranelift_codegen::ir::Signature;
use cranelift_module::{DataDescription, DataId, FuncId as ClifFuncId, Linkage, Module};
use cranelift_object::ObjectModule;
use finch_abi::{SupportedTarget, symbols};
use finch_mir::{
    FuncId, MirCallee, MirConst, MirFunction, MirModule, MirType, Operand, Rvalue, StatementKind,
    TerminatorKind,
};

use crate::abi::{
    EntryMode, FuncAbi, OutcomeAllocation, compute_func_abi, emit_entry, known_runtime_signature,
};
use crate::descriptors::DescriptorTable;
use crate::error::CodegenError;
use crate::isa::{OptLevel, build_object_module, default_call_conv};
use crate::layout::{LayoutCache, PTR_CLIF_TYPE, StorageRepr};
use crate::lower::emit::ClifOutput;

/// Configuration options controlling MIR-to-object compilation.
#[derive(Debug, Clone)]
pub struct CodegenOptions {
    /// Target platform (defaults to validated host platform).
    pub target: SupportedTarget,
    /// Cranelift backend optimization level.
    pub opt_level: OptLevel,
    /// C `main` entry point emission strategy.
    pub entry_mode: EntryMode,
    /// Allocation strategy for 3-exit `OutcomeHeader` records.
    pub outcome_allocation: OutcomeAllocation,
    /// Capture deterministic CLIF IR text for every compiled function.
    pub capture_clif: bool,
    /// Original files for source locations in runtime diagnostics.
    pub source_map: Option<finch_diagnostics::SourceMap>,
}

impl CodegenOptions {
    /// Creates default options for `target`.
    pub const fn for_target(target: SupportedTarget) -> Self {
        Self {
            target,
            opt_level: OptLevel::Speed,
            entry_mode: EntryMode::RuntimeMain,
            outcome_allocation: OutcomeAllocation::StackSlot,
            capture_clif: false,
            source_map: None,
        }
    }

    /// Attach Finch source locations without embedding the source text.
    pub fn with_source_map(mut self, map: finch_diagnostics::SourceMap) -> Self {
        self.source_map = Some(map);
        self
    }

    /// Creates default options targeting the current validated host platform.
    pub fn host() -> Result<Self, CodegenError> {
        Ok(Self::for_target(SupportedTarget::host()?))
    }

    /// Sets the Cranelift optimization level.
    pub const fn with_opt_level(mut self, opt_level: OptLevel) -> Self {
        self.opt_level = opt_level;
        self
    }

    /// Sets the C process entry-point mode.
    pub const fn with_entry_mode(mut self, entry_mode: EntryMode) -> Self {
        self.entry_mode = entry_mode;
        self
    }

    /// Sets how 3-exit call outcome buffers are allocated.
    pub const fn with_outcome_allocation(mut self, outcome_allocation: OutcomeAllocation) -> Self {
        self.outcome_allocation = outcome_allocation;
        self
    }

    /// Enables or disables capturing CLIF IR text in [`CompiledObject::clif_ir`].
    pub const fn with_capture_clif(mut self, capture_clif: bool) -> Self {
        self.capture_clif = capture_clif;
        self
    }
}

/// Output of compiling a [`MirModule`] into a native object file.
#[derive(Debug, Clone)]
pub struct CompiledObject {
    /// Target platform for which this object was emitted.
    pub target: SupportedTarget,
    /// Raw Mach-O (macOS arm64) or ELF (Linux) object bytes.
    pub object_bytes: Vec<u8>,
    /// Optional deterministic CLIF IR dump of all lowered functions.
    pub clif_ir: Option<String>,
}

/// Metadata cached per `par let` child thunk wrapper function.
#[derive(Debug, Clone)]
pub struct ParThunkEntry {
    pub entry_clif_id: ClifFuncId,
    pub abandon_clif_id: ClifFuncId,
    pub discard_clif_id: ClifFuncId,
    pub ctx_size: usize,
    pub arg_offsets: Vec<(usize, crate::layout::TypeLayout)>,
    pub outcome_size: usize,
}

/// Shared module-level compilation state passed into function lowering.
pub struct ModuleCodegen<'a> {
    pub mir: &'a MirModule,
    pub object_module: ObjectModule,
    pub target: SupportedTarget,
    pub outcome_allocation: OutcomeAllocation,
    pub layouts: LayoutCache,
    pub func_ids: HashMap<FuncId, ClifFuncId>,
    actor_bodies: HashMap<FuncId, ClifFuncId>,
    frame_costs: stack::FrameCosts,
    frame_captures: captures::FrameCaptures,
    /// Process-lifetime cells keyed by declaration, including distinct
    /// globals with the same spelling or initial value.
    module_slots: HashMap<i128, DataId>,
    source_map: Option<&'a finch_diagnostics::SourceMap>,
    debug: Option<debug::DebugInfo<'a>>,
    traps: traps::TrapTable,
    pub func_abis: HashMap<FuncId, FuncAbi>,
    // Cranelift owns the signature and checks redeclarations. Keep only
    // the ID needed to reference an import while emitting function bodies.
    extern_funcs: HashMap<String, ClifFuncId>,
    /// One fixed-signature native trampoline per imported Rust symbol.
    rust_thunks: HashMap<String, ClifFuncId>,
    pub descriptors: DescriptorTable,
    pub string_literals: HashMap<String, DataId>,
    pub par_thunk_entries: HashMap<FuncId, ParThunkEntry>,
    /// Cached `TypeDesc` for the 16-byte `{ fn_ptr, orig_env }` ARC closure wrapper used by TBB thunks.
    pub tbb_closure_wrap_desc: Option<DataId>,
    /// Cached `RtUnaryThunk` / `RtBinaryThunk` adapter functions keyed by `(param_tys, ret_ty)`.
    pub tbb_slot_thunks: HashMap<(Vec<MirType>, MirType), ClifFuncId>,
    /// Cached `RtBodyThunk` `(ctx) -> u8` adapter for `rt_tasks_with_cancellation_run`.
    pub tbb_cancel_body_thunk: Option<ClifFuncId>,
    /// Cached `RtAcceptThunk` `(listener_box, out_sock) -> u8` adapter for `rt_listener_connections_stream`.
    pub tbb_accept_thunk: Option<ClifFuncId>,
    pub clif_dumps: Vec<(String, String)>,
}

impl<'a> ModuleCodegen<'a> {
    /// Called by the crate's entry points after MIR verification.
    pub(super) fn compile(
        mir: &'a MirModule,
        options: &'a CodegenOptions,
    ) -> Result<CompiledObject, CodegenError> {
        let module_name = if mir.name.is_empty() {
            "finch_module"
        } else {
            mir.name.as_str()
        };
        let object_module = build_object_module(module_name, options.target, options.opt_level)?;
        let layouts = LayoutCache::build(mir);

        let mut cg = Self {
            mir,
            object_module,
            target: options.target,
            outcome_allocation: options.outcome_allocation,
            layouts,
            func_ids: HashMap::new(),
            actor_bodies: HashMap::new(),
            frame_costs: stack::FrameCosts::default(),
            frame_captures: captures::FrameCaptures::infer(mir),
            module_slots: HashMap::new(),
            source_map: options.source_map.as_ref(),
            debug: options
                .source_map
                .as_ref()
                .filter(|_| options.opt_level == OptLevel::None)
                .map(debug::DebugInfo::new),
            traps: traps::TrapTable::default(),
            func_abis: HashMap::new(),
            extern_funcs: HashMap::new(),
            rust_thunks: HashMap::new(),
            descriptors: DescriptorTable::default(),
            string_literals: HashMap::new(),
            par_thunk_entries: HashMap::new(),
            tbb_closure_wrap_desc: None,
            tbb_slot_thunks: HashMap::new(),
            tbb_cancel_body_thunk: None,
            tbb_accept_thunk: None,
            clif_dumps: Vec::new(),
        };

        // Phase 1: Declare all MIR functions up front.
        cg.declare_all_mir_functions()?;

        // Phase 2: Declare static string literals and all referenced external/runtime imports.
        cg.declare_string_literals()?;
        cg.declare_referenced_externs(options.entry_mode)?;

        // Keep one ordered stream of named functions throughout emission.
        let mut dumps = Vec::new();
        let mut output = if options.capture_clif {
            ClifOutput::Named(&mut dumps)
        } else {
            ClifOutput::Skip
        };

        // Phase 3: Emit all static `TypeDesc`s, `WitnessTable`s, closure env descriptors,
        //          array `ElemOps`, and generated ARC/drop hooks.
        cg.descriptors = DescriptorTable::emit(
            &mut cg.object_module,
            cg.mir,
            &mut cg.layouts,
            &cg.func_ids,
            &cg.func_abis,
            cg.target,
            &mut output,
        )?;

        // Phase 4: Lower, verify, and define every MIR function body.
        for index in stack::callee_first(cg.mir) {
            func::emit_function(&mut cg, &mir.functions[index], &mut output)?;
        }

        // Phase 5: Emit C process entry point (`main` + `__finch_entry_trampoline`) when requested.
        if options.entry_mode != EntryMode::Library
            && let Some(entry_fid) = cg.resolve_entry_func()
        {
            let entry_clif_id = cg.func_ids[&entry_fid];
            let entry_abi = cg.func_abis[&entry_fid].clone();
            let entry_ret_ty = cg.mir.functions[entry_fid.index()].return_ty.clone();
            let rt_main_id = if options.entry_mode == EntryMode::RuntimeMain {
                Some(cg.ensure_known_runtime_import(symbols::RT_RUNTIME_MAIN)?)
            } else {
                None
            };
            emit_entry(
                &mut cg.object_module,
                cg.target,
                options.entry_mode,
                entry_clif_id,
                &entry_abi,
                &entry_ret_ty,
                rt_main_id,
                &mut output,
            )?;
        }
        cg.clif_dumps = dumps;

        // Phase 6: Finish object and return raw Mach-O / ELF bytes.
        let mut product = cg.object_module.finish();
        if let Some(debug) = cg.debug {
            debug.emit(&mut product)?;
        }
        cg.traps.emit(&mut product)?;
        let object_bytes = product
            .emit()
            .map_err(|e| CodegenError::Module(e.to_string()))?;

        let clif_ir = if options.capture_clif {
            let mut sym_by_id: HashMap<u32, String> = HashMap::new();
            for (mir_fid, clif_fid) in &cg.func_ids {
                sym_by_id.insert(
                    clif_fid.as_u32(),
                    cg.mir.functions[mir_fid.index()].symbol.clone(),
                );
            }
            for (name, clif_fid) in &cg.extern_funcs {
                sym_by_id.insert(clif_fid.as_u32(), name.clone());
            }

            let mut out = String::new();
            for (sym, ir) in &cg.clif_dumps {
                out.push_str(&format!("; === {sym} ===\n"));
                for line in ir.lines() {
                    if let Some(annotated) = annotate_clif_symbol_line(line, &sym_by_id) {
                        out.push_str(&annotated);
                    } else {
                        out.push_str(line);
                    }
                    out.push('\n');
                }
            }
            Some(out)
        } else {
            None
        };

        Ok(CompiledObject {
            target: options.target,
            object_bytes,
            clif_ir,
        })
    }

    fn resolve_entry_func(&self) -> Option<FuncId> {
        if let Some(id) = self.mir.entry_fn {
            return Some(id);
        }
        self.mir.find_function_by_symbol("finch_main").map(|f| f.id)
    }

    fn declare_all_mir_functions(&mut self) -> Result<(), CodegenError> {
        for mir_fn in &self.mir.functions {
            let abi = compute_func_abi(self.mir, mir_fn, &mut self.layouts, self.target);
            // Export functions with non-internal names so external tests or linkers can inspect them,
            // while avoiding collisions with C `main` (Finch's entry is `finch_main`).
            let linkage = if mir_fn.symbol == "main" {
                Linkage::Local
            } else {
                Linkage::Export
            };
            let clif_id = self
                .object_module
                .declare_function(&mir_fn.symbol, linkage, &abi.signature)
                .map_err(|e| CodegenError::Module(e.to_string()))?;
            if mir_fn.actor_guard.is_some() {
                let sig = actor::with_site(abi.signature.clone());
                let body = self
                    .object_module
                    .declare_anonymous_function(&sig)
                    .map_err(|e| CodegenError::Module(e.to_string()))?;
                self.actor_bodies.insert(mir_fn.id, body);
            }
            self.func_ids.insert(mir_fn.id, clif_id);
            self.func_abis.insert(mir_fn.id, abi);
        }
        Ok(())
    }

    fn declare_string_literals(&mut self) -> Result<(), CodegenError> {
        for (idx, text) in string_literals(self.mir).into_iter().enumerate() {
            let sym = format!("__finch_str_{idx}");
            let data_id = self
                .object_module
                .declare_data(&sym, Linkage::Local, false, false)
                .map_err(|e| CodegenError::Module(e.to_string()))?;
            let mut desc = DataDescription::new();
            desc.set_align(1);
            desc.define(text.as_bytes().to_vec().into_boxed_slice());
            self.object_module
                .define_data(data_id, &desc)
                .map_err(|e| CodegenError::Module(e.to_string()))?;
            self.string_literals.insert(text.to_owned(), data_id);
        }
        Ok(())
    }

    fn declare_referenced_externs(&mut self, entry_mode: EntryMode) -> Result<(), CodegenError> {
        if entry_mode == EntryMode::RuntimeMain && self.resolve_entry_func().is_some() {
            let _ = self.ensure_known_runtime_import(symbols::RT_RUNTIME_MAIN)?;
        }

        // Only explicit Runtime calls populate this set. A previous Foreign
        // or trusted Builtin import must never authorize a raw runtime name.
        let mut runtime_calls = HashSet::new();
        for mir_fn in &self.mir.functions {
            for block in &mir_fn.blocks {
                for stmt in &block.statements {
                    match &stmt.kind {
                        StatementKind::Assign { value, .. } => {
                            let mut has_non_empty_str = false;
                            value.for_each_operand(|op| {
                                if let Operand::Const(MirConst::String(s)) = op
                                    && !s.is_empty()
                                {
                                    has_non_empty_str = true;
                                }
                            });
                            if has_non_empty_str {
                                let _ =
                                    self.ensure_known_runtime_import(symbols::RT_STRING_FROM_UTF8)?;
                            }
                            match value {
                                Rvalue::AllocClass { .. } | Rvalue::BoxExistential { .. } => {
                                    let _ =
                                        self.ensure_known_runtime_import(symbols::RT_ALLOC_OBJ)?;
                                }
                                Rvalue::AllocClosure { captures, .. } if !captures.is_empty() => {
                                    let _ =
                                        self.ensure_known_runtime_import(symbols::RT_ALLOC_OBJ)?;
                                }
                                Rvalue::IsUnique(_) => {
                                    let _ =
                                        self.ensure_known_runtime_import(symbols::RT_RC_IS_UNIQUE)?;
                                }
                                Rvalue::WeakLoad(_) => {
                                    let _ =
                                        self.ensure_known_runtime_import(symbols::RT_WEAK_LOAD)?;
                                }
                                Rvalue::Aggregate {
                                    kind: finch_mir::AggregateKind::Array(_),
                                    operands,
                                } if !operands.is_empty() => {
                                    let _ =
                                        self.ensure_known_runtime_import(symbols::RT_ARRAY_NEW)?;
                                    let _ =
                                        self.ensure_known_runtime_import(symbols::RT_ARRAY_PUSH)?;
                                }
                                _ => {}
                            }
                        }
                        StatementKind::WeakStore { .. } => {
                            let _ = self.ensure_known_runtime_import(symbols::RT_WEAK_STORE)?;
                        }
                        StatementKind::WeakClear(_) => {
                            let _ = self.ensure_known_runtime_import(symbols::RT_WEAK_CLEAR)?;
                        }
                        StatementKind::RcInc(_) => {
                            let _ = self.ensure_known_runtime_import(symbols::RT_RC_INC)?;
                        }
                        StatementKind::RcDec { cyclic, .. } => {
                            if *cyclic {
                                let _ =
                                    self.ensure_known_runtime_import(symbols::RT_RC_DEC_CYCLIC)?;
                            } else {
                                let _ =
                                    self.ensure_known_runtime_import(symbols::RT_RC_DEC_ACYCLIC)?;
                            }
                        }
                        StatementKind::MakeShared(_) => {
                            let _ = self.ensure_known_runtime_import(symbols::RT_MAKE_SHARED)?;
                        }
                        StatementKind::MakeSharedLeaves(_) => {
                            let _ =
                                self.ensure_known_runtime_import(symbols::RT_MAKE_SHARED_LEAVES)?;
                        }
                        StatementKind::FlushSuspects => {
                            let _ = self.ensure_known_runtime_import(symbols::RT_FLUSH_SUSPECTS)?;
                        }
                        StatementKind::SetCancelMask(_) => {
                            let _ =
                                self.ensure_known_runtime_import(symbols::RT_SCOPED_MASK_SET)?;
                        }
                        StatementKind::PollCheck => {
                            let _ = self.ensure_known_runtime_import(symbols::RT_POLL_CHECK)?;
                        }
                        _ => {}
                    }
                }

                if let Some(term) = &block.terminator
                    && let TerminatorKind::Call {
                        callee,
                        args,
                        dest,
                        err,
                        cancel,
                        ..
                    } = &term.kind
                {
                    if self.outcome_allocation == OutcomeAllocation::Heap {
                        let needs_outcome = match callee {
                            MirCallee::Direct(fid) => self
                                .func_abis
                                .get(fid)
                                .is_some_and(|a| a.mode == crate::abi::FuncAbiMode::ThreeExit),
                            // Dynamic witnesses always call a uniform ThreeExit thunk.
                            MirCallee::DynamicWitness { .. } => true,
                            MirCallee::Witness { table, slot } => self
                                .mir
                                .witness_table(*table)
                                .and_then(|wt| wt.methods.get(*slot))
                                .and_then(|fid| self.func_abis.get(fid))
                                .is_some_and(|a| a.mode == crate::abi::FuncAbiMode::ThreeExit),
                            MirCallee::Closure(_) | MirCallee::FnPtr(_) => {
                                err.is_some() || cancel.is_some()
                            }
                            MirCallee::Runtime(_)
                            | MirCallee::Foreign(_)
                            | MirCallee::Builtin(_) => false,
                        };
                        if needs_outcome {
                            let _ = self.ensure_known_runtime_import(symbols::RT_OUTCOME_NEW)?;
                            let _ = self.ensure_known_runtime_import(symbols::RT_OUTCOME_FREE)?;
                        }
                    }

                    match callee {
                        MirCallee::Builtin(id) => {
                            let decl = id.declaration();
                            if !decl.targets.contains(&self.target)
                                || args.len() != decl.params.len()
                            {
                                return Err(CodegenError::Module(format!(
                                    "incompatible builtin declaration for `{}`",
                                    decl.symbol
                                )));
                            }
                            if decl.lowering == finch_abi::builtins::Lowering::Runtime {
                                self.ensure_known_runtime_import(decl.symbol)?;
                            }
                        }
                        MirCallee::Runtime(name) | MirCallee::Foreign(name) => {
                            let runtime = matches!(callee, MirCallee::Runtime(_));
                            if runtime && !runtime_calls.insert(name.as_str()) {
                                continue;
                            }
                            if finch_abi::builtins::lookup_symbol(name).is_some() {
                                return Err(CodegenError::Module(format!(
                                    "private builtin {name} requires a trusted declaration"
                                )));
                            }
                            if !runtime && let Some(abi) = self.mir.rust_functions.get(name) {
                                rust_bridge::declare(self, name, abi)?;
                                continue;
                            }
                            let sig =
                                match known_runtime_signature(name, default_call_conv(self.target))
                                {
                                    Some(sig) => sig,
                                    // Polymorphic runtime operations and the par error
                                    // pseudo-call expand during terminator lowering.
                                    None if runtime
                                        && name != "rt_unpack_par_err"
                                        && finch_abi::lookup_runtime_symbol(name).is_none() =>
                                    {
                                        return Err(CodegenError::Module(format!(
                                            "unknown runtime operation {name}"
                                        )));
                                    }
                                    None => self.infer_extern_signature(
                                        mir_fn,
                                        args,
                                        dest.as_ref(),
                                        err.is_some() || cancel.is_some(),
                                    ),
                                };
                            self.declare_import(name, &sig)?;
                        }
                        MirCallee::Closure(_) => {
                            let _ = self.ensure_known_runtime_import(symbols::RT_RC_INC)?;
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(())
    }

    /// Ensures a known `finch-rt` symbol is declared as an `Import` in the object module.
    pub fn ensure_known_runtime_import(&mut self, name: &str) -> Result<ClifFuncId, CodegenError> {
        if let Some(id) = self.extern_funcs.get(name) {
            return Ok(*id);
        }
        let call_conv = default_call_conv(self.target);
        let sig = known_runtime_signature(name, call_conv).ok_or_else(|| {
            CodegenError::Module(format!("unknown built-in runtime symbol `{name}`"))
        })?;
        self.declare_import(name, &sig)
    }

    /// Reuse an existing declaration only when the inferred ABI agrees.
    /// Let Cranelift diagnose incompatible declarations as usual.
    fn declare_import(&mut self, name: &str, sig: &Signature) -> Result<ClifFuncId, CodegenError> {
        if let Some(&id) = self.extern_funcs.get(name)
            && &self
                .object_module
                .declarations()
                .get_function_decl(id)
                .signature
                == sig
        {
            return Ok(id);
        }
        let id = self
            .object_module
            .declare_function(name, Linkage::Import, sig)
            .map_err(|e| CodegenError::Module(e.to_string()))?;
        self.extern_funcs.insert(name.to_owned(), id);
        Ok(id)
    }

    /// Infer a signature from the MIR call site when there is no fixed ABI.
    fn infer_extern_signature(
        &mut self,
        mir_fn: &MirFunction,
        args: &[Operand],
        dest: Option<&finch_mir::Place>,
        has_status_edges: bool,
    ) -> Signature {
        let mut sig = Signature::new(default_call_conv(self.target));
        let dest_ty = dest.and_then(|p| self.mir.place_ty(mir_fn, p));

        // If the return type is an aggregate (`StorageRepr::Memory`), pass a leading out-pointer.
        let ret_layout = dest_ty
            .as_ref()
            .map(|ty| self.layouts.type_layout(self.mir, ty));
        match ret_layout.as_ref().map(|l| &l.repr) {
            Some(StorageRepr::Memory { .. }) => {
                sig.params
                    .push(cranelift_codegen::ir::AbiParam::new(PTR_CLIF_TYPE));
            }
            Some(StorageRepr::Scalar(clif_ty)) => {
                sig.returns
                    .push(cranelift_codegen::ir::AbiParam::new(*clif_ty));
            }
            Some(StorageRepr::ZeroSized) | None => {
                if has_status_edges {
                    sig.returns.push(cranelift_codegen::ir::AbiParam::new(
                        cranelift_codegen::ir::types::I8,
                    ));
                }
            }
        }

        for arg in args {
            let arg_ty = self.operand_ty(mir_fn, arg);
            let layout = self.layouts.type_layout(self.mir, &arg_ty);
            match layout.repr {
                StorageRepr::ZeroSized => {}
                StorageRepr::Scalar(t) => {
                    let signed = matches!(arg_ty, MirType::Int { signed: true, .. });
                    sig.params.push(crate::abi::c_parameter(t, signed));
                }
                StorageRepr::Memory { .. } => {
                    sig.params
                        .push(cranelift_codegen::ir::AbiParam::new(PTR_CLIF_TYPE));
                }
            }
        }
        sig
    }

    /// Resolves the concrete [`MirType`] of an [`Operand`] in `mir_fn`.
    pub fn operand_ty(&self, mir_fn: &MirFunction, op: &Operand) -> MirType {
        self.mir.operand_ty(mir_fn, op).unwrap_or(MirType::Void)
    }
}

/// Assign data symbol numbers in first-use order. The set is only a
/// membership index and both collections borrow the original MIR bytes.
fn string_literals<'a>(mir: &'a MirModule) -> Vec<&'a str> {
    let mut seen = HashSet::new();
    let mut literals = Vec::new();
    let mut collect_op = |op: &'a Operand| {
        if let Operand::Const(MirConst::String(s)) = op
            && !s.is_empty()
            && seen.insert(s.as_str())
        {
            literals.push(s.as_str());
        }
    };

    for func in &mir.functions {
        for block in &func.blocks {
            for stmt in &block.statements {
                match &stmt.kind {
                    StatementKind::Assign { value, .. } => {
                        value.for_each_operand(&mut collect_op);
                    }
                    StatementKind::WeakStore { value, .. } => collect_op(value),
                    _ => {}
                }
            }
            if let Some(term) = &block.terminator {
                term.kind.for_each_operand(&mut collect_op);
            }
        }
    }

    literals
}

/// Annotates Cranelift external function declaration lines (`fn0 = u0:3 sig1`)
/// with their human-readable symbol name (`; rt_outcome_new`) for readable CLIF dumps.
fn annotate_clif_symbol_line(line: &str, sym_by_id: &HashMap<u32, String>) -> Option<String> {
    let trimmed = line.trim();
    if !trimmed.starts_with("fn") {
        return None;
    }
    let u0_pos = trimmed.find("u0:")?;
    let after = &trimmed[u0_pos + 3..];
    let digits_end = after
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(after.len());
    let id: u32 = after[..digits_end].parse().ok()?;
    let sym = sym_by_id.get(&id)?;
    Some(format!("{line} ; {sym}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use finch_mir::{MirBuilder, Span};

    #[test]
    fn string_literals_keep_first_use_order_across_instructions_and_functions() {
        let mut mir = MirModule::new("literals");
        for (name, first, second) in [("one", "z", "α"), ("two", "α", "a")] {
            let mut b = MirBuilder::new_function(
                mir.next_func_id(),
                name,
                vec![],
                MirType::Void,
                Span::DUMMY,
            );
            for text in [first, "", first] {
                let temp = b.new_temp(MirType::String, None, Span::DUMMY);
                b.assign(temp, Rvalue::Use(Operand::const_str(text)), Span::DUMMY);
            }
            let done = b.new_block();
            b.call(
                MirCallee::runtime(symbols::RT_PRINT_STR),
                vec![Operand::const_str(second)],
                None,
                done,
                None,
                None,
                false,
                Span::DUMMY,
            );
            b.switch_to_block(done);
            b.ret(Span::DUMMY);
            mir.add_function(b.finish());
        }
        assert_eq!(string_literals(&mir), ["z", "α", "a"]);
    }
}
