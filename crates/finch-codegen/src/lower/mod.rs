//! MIR-to-Cranelift lowering orchestrator (`mod.rs`, `func.rs`, `rvalue.rs`, `stmt.rs`, `term.rs`).
//!
//! Lowering follows the module-level two-phase contract (`guide/src/getting-started.md#running-single-file-scripts-with-finchc` line 50):
//! 1. Declare all MIR functions, runtime imports, foreign imports, and static
//!    descriptors (`TypeDesc`, `WitnessTable`, closure envs, `ElemOps`) upfront.
//! 2. Lower each `MirFunction` with `FunctionBuilder`, verify its CLIF IR with
//!    `cranelift_codegen::verify_function`, and call `define_function`.
//! 3. Optionally emit the C `main` entry point and trampoline.

pub mod func;
pub mod rvalue;
pub mod stmt;
pub mod term;

use std::collections::HashMap;

use cranelift_codegen::ir::Signature;
use cranelift_module::{DataDescription, DataId, FuncId as ClifFuncId, Linkage, Module};
use cranelift_object::ObjectModule;
use finch_abi::{SupportedTarget, symbols};
use finch_mir::{
    FuncId, MirCallee, MirConst, MirFunction, MirModule, MirType, Operand, Rvalue, StatementKind,
    TerminatorKind,
};

use crate::abi::{
    EntryMode, FuncAbi, OutcomeAllocation, compute_func_abi, emit_c_entry_point,
    known_runtime_signature,
};
use crate::descriptors::DescriptorTable;
use crate::error::CodegenError;
use crate::isa::{OptLevel, build_object_module, default_call_conv};
use crate::layout::{LayoutCache, PTR_CLIF_TYPE, StorageRepr};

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
    /// Run `finch_mir::verify_module` before lowering (default `true`).
    pub verify_mir: bool,
    /// Capture deterministic CLIF IR text for every compiled function.
    pub capture_clif: bool,
}

impl CodegenOptions {
    /// Creates default options for `target`.
    pub const fn for_target(target: SupportedTarget) -> Self {
        Self {
            target,
            opt_level: OptLevel::Speed,
            entry_mode: EntryMode::RuntimeMain,
            outcome_allocation: OutcomeAllocation::StackSlot,
            verify_mir: true,
            capture_clif: false,
        }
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

    /// Enables or disables pre-lowering MIR verification.
    pub const fn with_verify_mir(mut self, verify_mir: bool) -> Self {
        self.verify_mir = verify_mir;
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
    pub func_abis: HashMap<FuncId, FuncAbi>,
    pub extern_funcs: HashMap<String, (ClifFuncId, Signature)>,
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
    /// Compiles `mir` into a finished [`CompiledObject`].
    pub fn compile(
        mir: &'a MirModule,
        options: &CodegenOptions,
    ) -> Result<CompiledObject, CodegenError> {
        if options.verify_mir {
            finch_mir::verify_module(mir).map_err(|errs| {
                let joined = errs
                    .iter()
                    .map(|e| e.to_string())
                    .collect::<Vec<_>>()
                    .join("\n");
                CodegenError::MirVerification(joined)
            })?;
        }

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
            func_abis: HashMap::new(),
            extern_funcs: HashMap::new(),
            descriptors: DescriptorTable::default(),
            string_literals: HashMap::new(),
            par_thunk_entries: HashMap::new(),
            tbb_closure_wrap_desc: None,
            tbb_slot_thunks: HashMap::new(),
            tbb_cancel_body_thunk: None,
            tbb_accept_thunk: None,
            clif_dumps: Vec::new(),
        };

        // Phase 1: Declare all MIR functions upfront (`guide/src/getting-started.md#running-single-file-scripts-with-finchc` line 50).
        cg.declare_all_mir_functions()?;

        // Phase 2: Declare static string literals and all referenced external/runtime imports.
        cg.declare_string_literals()?;
        cg.declare_referenced_externs(options.entry_mode)?;

        // Phase 3: Emit all static `TypeDesc`s, `WitnessTable`s, closure env descriptors,
        //          array `ElemOps`, and generated ARC/drop hooks.
        cg.descriptors = DescriptorTable::emit_all(
            &mut cg.object_module,
            cg.mir,
            &mut cg.layouts,
            &cg.func_ids,
            &cg.func_abis,
            cg.target,
        )?;
        if options.capture_clif {
            cg.clif_dumps.extend(cg.descriptors.clif_dumps.clone());
        }

        // Phase 4: Lower, verify, and define every MIR function body.
        for mir_fn in &cg.mir.functions {
            let ir_text = func::lower_function(&mut cg, mir_fn)?;
            if options.capture_clif {
                cg.clif_dumps.push((mir_fn.symbol.clone(), ir_text));
            }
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
            let entry_dumps = emit_c_entry_point(
                &mut cg.object_module,
                cg.target,
                options.entry_mode,
                entry_clif_id,
                &entry_abi,
                &entry_ret_ty,
                rt_main_id,
            )?;
            if options.capture_clif {
                cg.clif_dumps.extend(entry_dumps);
            }
        }

        // Phase 6: Finish object and return raw Mach-O / ELF bytes.
        let product = cg.object_module.finish();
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
            for (name, (clif_fid, _)) in &cg.extern_funcs {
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
            self.func_ids.insert(mir_fn.id, clif_id);
            self.func_abis.insert(mir_fn.id, abi);
        }
        Ok(())
    }

    fn declare_string_literals(&mut self) -> Result<(), CodegenError> {
        let mut literals: Vec<String> = Vec::new();
        let mut collect_op = |op: &Operand| {
            if let Operand::Const(MirConst::String(s)) = op
                && !s.is_empty()
                && !literals.contains(s)
            {
                literals.push(s.clone());
            }
        };

        for func in &self.mir.functions {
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

        for (idx, text) in literals.into_iter().enumerate() {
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
            self.string_literals.insert(text, data_id);
        }
        Ok(())
    }

    fn declare_referenced_externs(&mut self, entry_mode: EntryMode) -> Result<(), CodegenError> {
        if entry_mode == EntryMode::RuntimeMain && self.resolve_entry_func().is_some() {
            let _ = self.ensure_known_runtime_import(symbols::RT_RUNTIME_MAIN)?;
        }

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
                            MirCallee::Witness { table, slot } => self
                                .mir
                                .witness_table(*table)
                                .and_then(|wt| wt.methods.get(*slot))
                                .and_then(|fid| self.func_abis.get(fid))
                                .is_some_and(|a| a.mode == crate::abi::FuncAbiMode::ThreeExit),
                            MirCallee::Closure(_) | MirCallee::FnPtr(_) => {
                                err.is_some() || cancel.is_some()
                            }
                            MirCallee::Runtime(_) | MirCallee::Foreign(_) => false,
                        };
                        if needs_outcome {
                            let _ = self.ensure_known_runtime_import(symbols::RT_OUTCOME_NEW)?;
                            let _ = self.ensure_known_runtime_import(symbols::RT_OUTCOME_FREE)?;
                        }
                    }

                    match callee {
                        MirCallee::Runtime(name) | MirCallee::Foreign(name) => {
                            let sig = self.compute_extern_call_sig(
                                mir_fn,
                                name,
                                args,
                                dest.as_ref(),
                                err.is_some() || cancel.is_some(),
                            );
                            let _ = self.ensure_extern_import(name, sig)?;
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
        if let Some((id, _)) = self.extern_funcs.get(name) {
            return Ok(*id);
        }
        let call_conv = default_call_conv(self.target);
        let sig = known_runtime_signature(name, call_conv).ok_or_else(|| {
            CodegenError::Module(format!("unknown built-in runtime symbol `{name}`"))
        })?;
        self.ensure_extern_import(name, sig)
    }

    /// Declares or retrieves an external C ABI function import with `sig`.
    pub fn ensure_extern_import(
        &mut self,
        name: &str,
        sig: Signature,
    ) -> Result<ClifFuncId, CodegenError> {
        if let Some((id, _)) = self.extern_funcs.get(name) {
            return Ok(*id);
        }
        let id = self
            .object_module
            .declare_function(name, Linkage::Import, &sig)
            .map_err(|e| CodegenError::Module(e.to_string()))?;
        self.extern_funcs.insert(name.to_owned(), (id, sig));
        Ok(id)
    }

    /// Resolves the C ABI signature for a `Runtime` or `Foreign` call site.
    pub fn compute_extern_call_sig(
        &mut self,
        mir_fn: &MirFunction,
        name: &str,
        args: &[Operand],
        dest: Option<&finch_mir::Place>,
        has_status_edges: bool,
    ) -> Signature {
        let call_conv = default_call_conv(self.target);
        if let Some(known) = known_runtime_signature(name, call_conv) {
            return known;
        }
        if let Some((_, existing)) = self.extern_funcs.get(name) {
            return existing.clone();
        }

        let mut sig = Signature::new(call_conv);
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
                StorageRepr::Scalar(t) => sig.params.push(cranelift_codegen::ir::AbiParam::new(t)),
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
        match op {
            Operand::Const(c) => c.ty(),
            Operand::Copy(p) | Operand::Move(p) => {
                self.mir.place_ty(mir_fn, p).unwrap_or(MirType::Void)
            }
        }
    }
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
