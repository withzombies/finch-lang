//! MIR-to-Cranelift lowering orchestrator (`mod.rs`, `func.rs`, `rvalue.rs`, `stmt.rs`, `term.rs`).
//!
//! Declaration order fixes symbol ids before deterministic callee-first lowering.
//! 1. Declare all MIR functions, runtime imports, foreign imports, and static
//!    descriptors (`TypeDesc`, `WitnessTable`, closure envs, `ElemOps`) upfront.
//! 2. Lower each `MirFunction` with `FunctionBuilder`. Other threads verify its
//!    CLIF IR once with `cranelift_codegen::verify_function` and compile it
//!    (`stack.rs`) while this one lowers the next function.
//! 3. Optionally emit the C `main` entry point and trampoline.
//! 4. Write all of it to the object file in the order of its declaration, on
//!    this thread (`code_module.rs`).

mod actor;
mod builtins;
mod captures;
pub(crate) mod code_module;
mod debug;
mod elements;
pub(crate) mod emit;
pub mod func;
mod report;
mod rust_bridge;
pub mod rvalue;
mod stack;
pub mod stmt;
pub mod term;
mod traps;
mod workers;

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::thread::scope;

use cranelift_codegen::ir::{AbiParam, Signature, types};
use cranelift_module::{DataDescription, DataId, FuncId as ClifFuncId, Linkage, Module};
use finch_abi::{SupportedTarget, symbols};
use finch_mir::{
    FuncId, MirCallee, MirConst, MirFunction, MirModule, MirType, Operand, Rvalue, StatementKind,
    TerminatorKind,
};

use crate::abi::{
    EntryMode, FuncAbi, OutcomeAllocation, RuntimeStart, compute_func_abi, emit_entry,
    known_runtime_signature,
};
use crate::descriptors::{DescriptorTable, Emitter};
use crate::error::CodegenError;
use crate::isa::{OptLevel, build_isa, default_call_conv, object_module};
use crate::layout::{LayoutCache, PTR_ALIGN, PTR_CLIF_TYPE, PTR_SIZE, StorageRepr};
use crate::lower::code_module::CodeModule;
use crate::lower::emit::{ClifOutput, static_buffer};
use crate::lower::workers::Workers;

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
    /// Fixes the order of dictionaries and sets for this executable. Without
    /// it the runtime draws a random seed at each start.
    pub hash_seed: Option<u64>,
    /// How many threads make the code. Without it all builds in this process
    /// share the cores. The object file is the same with any number.
    pub threads: Option<NonZeroUsize>,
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
            hash_seed: None,
            threads: None,
        }
    }

    /// Attach Finch source locations without embedding the source text.
    pub fn with_source_map(mut self, map: finch_diagnostics::SourceMap) -> Self {
        self.source_map = Some(map);
        self
    }

    /// Sets the hash seed that the executable starts with.
    pub const fn with_hash_seed(mut self, hash_seed: Option<u64>) -> Self {
        self.hash_seed = hash_seed;
        self
    }

    /// Sets how many threads make the code.
    pub const fn with_threads(mut self, threads: NonZeroUsize) -> Self {
        self.threads = Some(threads);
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
    /// The hash seed of [`CodegenOptions`], for the report of a failed test.
    pub hash_seed: Option<u64>,
}

/// What a word for the whole process holds.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ModuleSlot {
    /// An atomic or service, by its declaration. Two of them can have the same
    /// spelling or initial value.
    State(i128),
    /// A constant, by the function that makes it.
    Constant(FuncId),
}

/// Shared module-level compilation state passed into function lowering.
pub struct ModuleCodegen<'a> {
    pub mir: &'a MirModule,
    pub(crate) object_module: CodeModule<'a>,
    pub target: SupportedTarget,
    pub outcome_allocation: OutcomeAllocation,
    pub layouts: LayoutCache,
    pub func_ids: HashMap<FuncId, ClifFuncId>,
    actor_bodies: HashMap<FuncId, ClifFuncId>,
    frame_captures: captures::FrameCaptures,
    module_slots: HashMap<ModuleSlot, DataId>,
    source_map: Option<&'a finch_diagnostics::SourceMap>,
    has_debug_info: bool,
    pub func_abis: HashMap<FuncId, FuncAbi>,
    // Cranelift owns the signature and checks redeclarations. Keep only
    // the ID needed to reference an import while emitting function bodies.
    extern_funcs: HashMap<String, ClifFuncId>,
    /// Subset of `extern_funcs` whose names appear in `finch_abi::traps::CALLS`,
    /// maintained incrementally so `emit_function` avoids rebuilding it per body.
    checked_trap_funcs: Vec<ClifFuncId>,
    /// `FuncId`s registered as class `Drop.drop(self)` hooks for O(1) lookup.
    drop_fns: HashSet<FuncId>,
    /// One fixed-signature native trampoline per imported Rust symbol.
    rust_thunks: HashMap<String, ClifFuncId>,
    pub descriptors: DescriptorTable,
    /// Whether the functions of a table that lowering asks for are recorded
    /// in `clif_dumps`, from where the dump of the module collects them.
    capture_clif: bool,
    pub string_literals: HashMap<String, DataId>,
    par_thunk_entries: HashMap<FuncId, term::ParThunkEntry>,
    /// What the runtime's calls into Finch closures share: the descriptor of
    /// a function with its environment, and a thunk for each closure type.
    callback_desc: Option<DataId>,
    slot_thunks: HashMap<(Vec<MirType>, MirType), ClifFuncId>,
    body_thunk: Option<ClifFuncId>,
    environment_thunk: Option<ClifFuncId>,
    accept_thunk: Option<ClifFuncId>,
    /// The functions of tables made since the last function of the program.
    clif_dumps: Vec<(String, String)>,
}

/// Native code knows one convention for a closure: the caller lends the
/// environment, which starts with the address of the code. MIR that was
/// elaborated for a callee that takes the environment over would release it
/// once too often, so refuse it where a closure is made or called.
///
/// Only those two places are checked. A function that just hands a closure
/// on, to another function or to the runtime, passes: the thunks behind a
/// runtime callback lend the environment whatever the flag says. Lowering
/// from source always sets the flag, so only MIR built by hand gets here.
fn lends_environments(mir: &MirModule) -> Result<(), CodegenError> {
    if mir.lends_receivers {
        return Ok(());
    }
    for function in &mir.functions {
        for block in &function.blocks {
            let made = block.statements.iter().find(|statement| {
                matches!(
                    statement.kind,
                    StatementKind::Assign {
                        value: Rvalue::AllocClosure { .. },
                        ..
                    }
                )
            });
            let called = block.terminator.as_ref().filter(|terminator| {
                matches!(
                    terminator.kind,
                    TerminatorKind::Call {
                        callee: MirCallee::Closure(_),
                        ..
                    }
                )
            });
            let Some(span) = made.map(|s| s.span).or(called.map(|t| t.span)) else {
                continue;
            };
            return Err(CodegenError::InvalidMir {
                function: function.symbol.clone(),
                message: "native code needs a module whose closures lend their environment \
                          (`lends_receivers`)"
                    .to_owned(),
                span,
            });
        }
    }
    Ok(())
}

impl<'a> ModuleCodegen<'a> {
    /// Called by the crate's entry points after MIR verification.
    pub(super) fn compile(
        mir: &MirModule,
        options: &CodegenOptions,
    ) -> Result<CompiledObject, CodegenError> {
        lends_environments(mir)?;
        let isa = build_isa(options.target, options.opt_level, !mir.declared.is_empty())?;
        let module_name = if mir.name.is_empty() {
            "finch_module"
        } else {
            mir.name.as_str()
        };
        let object = object_module(module_name, isa.clone())?;
        let sources = options.source_map.as_ref();
        let debug = sources
            .filter(|_| options.opt_level == OptLevel::None)
            .map(debug::DebugInfo::new);
        scope(|scope| {
            let workers = Workers::new(scope, options.threads);
            let module = CodeModule::new(object, isa, workers, debug);
            ModuleCodegen::new(mir, options, module).generate(options)
        })
    }

    fn new(mir: &'a MirModule, options: &'a CodegenOptions, object_module: CodeModule<'a>) -> Self {
        Self {
            mir,
            object_module,
            target: options.target,
            outcome_allocation: options.outcome_allocation,
            layouts: LayoutCache::build(mir),
            func_ids: HashMap::new(),
            actor_bodies: HashMap::new(),
            frame_captures: captures::FrameCaptures::infer(mir),
            module_slots: HashMap::new(),
            source_map: options.source_map.as_ref(),
            has_debug_info: options.source_map.is_some() && options.opt_level == OptLevel::None,
            func_abis: HashMap::new(),
            extern_funcs: HashMap::new(),
            checked_trap_funcs: Vec::new(),
            drop_fns: mir.classes.iter().filter_map(|c| c.drop_fn).collect(),
            rust_thunks: HashMap::new(),
            descriptors: DescriptorTable::default(),
            capture_clif: options.capture_clif,
            string_literals: HashMap::new(),
            par_thunk_entries: HashMap::new(),
            callback_desc: None,
            slot_thunks: HashMap::new(),
            body_thunk: None,
            environment_thunk: None,
            accept_thunk: None,
            clif_dumps: Vec::new(),
        }
    }

    fn generate(mut self, options: &CodegenOptions) -> Result<CompiledObject, CodegenError> {
        // Keep one ordered stream of named functions throughout emission.
        let mut dumps = Vec::new();
        let mut output = if options.capture_clif {
            ClifOutput::Named(&mut dumps)
        } else {
            ClifOutput::Skip
        };
        let lowered = self.lower_all(options, &mut output);
        // The functions before a mistake come first, whether or not a thread
        // had finished them.
        self.object_module.write_all()?;
        lowered?;
        let symbols = options.capture_clif.then(|| self.symbols());
        let mut file = self.object_module.into_file();
        if !self.mir.declared.is_empty() {
            for calls in &file.passed {
                file.traps.record_passage(calls);
            }
        }

        // Phase 6: Finish object and return raw Mach-O / ELF bytes.
        let mut product = file.object.finish();
        if let Some(debug) = file.debug {
            debug.emit(&mut product)?;
        }
        file.traps.emit(&mut product)?;
        let object_bytes = product
            .emit()
            .map_err(|e| CodegenError::Module(e.to_string()))?;

        let clif_ir = if let Some(symbols) = symbols {
            let mut out = String::new();
            for (sym, ir) in &dumps {
                out.push_str(&format!("; === {sym} ===\n"));
                for line in ir.lines() {
                    if let Some(annotated) = annotate_clif_symbol_line(line, &symbols) {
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
            hash_seed: options.hash_seed,
        })
    }

    /// Lower everything that goes into the object file.
    fn lower_all(
        &mut self,
        options: &CodegenOptions,
        output: &mut ClifOutput<'_>,
    ) -> Result<(), CodegenError> {
        // Phase 1: Declare all MIR functions up front.
        self.declare_all_mir_functions()?;

        // Phase 2: Declare static string literals and all referenced external/runtime imports.
        self.declare_string_literals()?;
        self.declare_referenced_externs(options.entry_mode)?;

        // Phase 3: Emit all static `TypeDesc`s, `WitnessTable`s, closure env descriptors
        //          and generated ARC/drop hooks. The tables of collections follow in
        //          phase 4, each where a function first asks for it.
        self.descriptors = DescriptorTable::emit(
            &mut self.object_module,
            self.mir,
            &mut self.layouts,
            &self.func_ids,
            &self.func_abis,
            self.target,
            output,
        )?;

        // Phase 4: Lower, verify, and define every MIR function body.
        for index in stack::callee_first(self.mir) {
            func::emit_function(self, &self.mir.functions[index], output)?;
            if let ClifOutput::Named(dumps) = output {
                dumps.append(&mut self.clif_dumps);
            }
        }

        // Phase 5: Emit C process entry point (`main` + `__finch_entry_trampoline`) when requested.
        if options.entry_mode != EntryMode::Library
            && let Some(entry_fid) = self.resolve_entry_func()
        {
            let entry_clif_id = self.func_ids[&entry_fid];
            let entry_abi = self.func_abis[&entry_fid].clone();
            let entry_ret_ty = self.mir.functions[entry_fid.index()].return_ty.clone();
            let runtime = if options.entry_mode == EntryMode::RuntimeMain {
                Some(RuntimeStart {
                    main: self.ensure_known_runtime_import(symbols::RT_RUNTIME_MAIN)?,
                    hash_seed: options.hash_seed,
                })
            } else {
                None
            };
            emit_entry(
                &mut self.object_module,
                self.target,
                entry_clif_id,
                &entry_abi,
                &entry_ret_ty,
                runtime,
                output,
            )?;
        }
        Ok(())
    }

    /// The symbols of functions by their numbers in the text of a dump.
    fn symbols(&self) -> HashMap<u32, String> {
        let mut sym_by_id: HashMap<u32, String> = HashMap::new();
        for (mir_fid, clif_fid) in &self.func_ids {
            sym_by_id.insert(
                clif_fid.as_u32(),
                self.mir.functions[mir_fid.index()].symbol.clone(),
            );
        }
        for (name, clif_fid) in &self.extern_funcs {
            sym_by_id.insert(clif_fid.as_u32(), name.clone());
        }
        sym_by_id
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
            let clif_id =
                self.object_module
                    .declare_function(&mir_fn.symbol, linkage, &abi.signature)?;
            if mir_fn.actor_guard.is_some() {
                let sig = actor::with_site(abi.signature.clone());
                let body = self.object_module.declare_anonymous_function(&sig)?;
                self.actor_bodies.insert(mir_fn.id, body);
            }
            self.func_ids.insert(mir_fn.id, clif_id);
            self.func_abis.insert(mir_fn.id, abi);
        }
        Ok(())
    }

    /// A word for the whole process that starts empty.
    fn module_slot(&mut self, slot: ModuleSlot) -> Result<DataId, CodegenError> {
        if let Some(&cell) = self.module_slots.get(&slot) {
            return Ok(cell);
        }
        let cell = self.object_module.declare_anonymous_data(true, false)?;
        let mut data = DataDescription::new();
        data.set_align(PTR_ALIGN as u64);
        data.define_zeroinit(PTR_SIZE);
        self.object_module.define_data(cell, &data)?;
        self.module_slots.insert(slot, cell);
        Ok(cell)
    }

    /// The runtime's table for storing values of type `ty` in slots. A table
    /// and its functions are made at the first request, while the function
    /// that asks is still open, and shared by every later one.
    pub(crate) fn elem_ops(&mut self, ty: &MirType) -> Result<DataId, CodegenError> {
        self.table(|tables, emitter| tables.elem_ops(emitter, ty))
    }

    /// The runtime's table for a set whose members have type `ty`.
    pub(crate) fn set_ops(&mut self, ty: &MirType) -> Result<DataId, CodegenError> {
        self.table(|tables, emitter| tables.set_ops(emitter, ty))
    }

    /// The runtime's table for a dictionary from `key` to `value`.
    pub(crate) fn dict_ops(
        &mut self,
        key: &MirType,
        value: &MirType,
    ) -> Result<DataId, CodegenError> {
        self.table(|tables, emitter| tables.dict_ops(emitter, key, value))
    }

    fn table(
        &mut self,
        find: impl FnOnce(&mut DescriptorTable, &mut Emitter<'_, '_, '_>) -> Result<DataId, CodegenError>,
    ) -> Result<DataId, CodegenError> {
        let mut output = if self.capture_clif {
            ClifOutput::Named(&mut self.clif_dumps)
        } else {
            ClifOutput::Skip
        };
        let mut emitter = Emitter {
            module: &mut self.object_module,
            mir: self.mir,
            layouts: &mut self.layouts,
            func_ids: &self.func_ids,
            func_abis: &self.func_abis,
            conv: default_call_conv(self.target),
            output: &mut output,
        };
        find(&mut self.descriptors, &mut emitter)
    }

    fn declare_string_literals(&mut self) -> Result<(), CodegenError> {
        let literals = string_literals(self.mir);
        if literals.is_empty() {
            return Ok(());
        }
        let module = &mut self.object_module;
        let kind = symbols::STRING_DESCRIPTOR;
        let kind = module.declare_data(kind, Linkage::Import, false, false)?;
        for (idx, text) in literals.into_iter().enumerate() {
            let symbol = format!("__finch_str_{idx}");
            // Like every string, it ends with a zero byte behind its length.
            let bytes = [text.as_bytes(), &[0]].concat();
            let data_id = static_buffer(module, &symbol, kind, [text.len(), 1], &bytes)?;
            self.string_literals.insert(text.to_owned(), data_id);
        }
        Ok(())
    }

    fn declare_referenced_externs(&mut self, entry_mode: EntryMode) -> Result<(), CodegenError> {
        if entry_mode == EntryMode::RuntimeMain && self.resolve_entry_func().is_some() {
            let _ = self.ensure_known_runtime_import(symbols::RT_RUNTIME_MAIN)?;
        }

        // Function bodies import most runtime functions when they first call
        // them. The calls that MIR spells out are checked here.
        // Only explicit Runtime calls populate this set. A previous Foreign
        // or trusted Builtin import must never authorize a raw runtime name.
        let mut runtime_calls = HashSet::new();
        for mir_fn in &self.mir.functions {
            for block in &mir_fn.blocks {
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
                            if runtime && finch_abi::is_inline(name) {
                                // Terminator lowering expands the operation
                                // into calls of other functions.
                                continue;
                            }
                            let sig =
                                match known_runtime_signature(name, default_call_conv(self.target))
                                {
                                    Some(sig) => sig,
                                    // The two channel functions and a foreign
                                    // function take their signature from the call.
                                    None if runtime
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
            .declare_function(name, Linkage::Import, sig)?;
        let old = self.extern_funcs.insert(name.to_owned(), id);
        if finch_abi::traps::CALLS.contains(&name) {
            if let Some(old_id) = old {
                self.checked_trap_funcs
                    .retain(|&existing| existing != old_id);
            }
            if !self.checked_trap_funcs.contains(&id) {
                self.checked_trap_funcs.push(id);
            }
        }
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
        let result = dest.and_then(|place| self.mir.place_ty(mir_fn, place));
        let result = result.map(|ty| self.layouts.type_layout(self.mir, &ty).repr);
        match result {
            // The caller passes the address of an aggregate result first.
            Some(StorageRepr::Memory { .. }) => sig.params.push(AbiParam::new(PTR_CLIF_TYPE)),
            Some(StorageRepr::Scalar(ty)) => sig.returns.push(AbiParam::new(ty)),
            Some(StorageRepr::ZeroSized) | None if has_status_edges => {
                sig.returns.push(AbiParam::new(types::I8));
            }
            Some(StorageRepr::ZeroSized) | None => {}
        }
        for arg in args {
            let ty = self.operand_ty(mir_fn, arg);
            let slot = self.layouts.type_layout(self.mir, &ty).parameter();
            let signed = matches!(ty, MirType::Int { signed: true, .. });
            sig.params
                .extend(slot.map(|slot| crate::abi::c_parameter(slot, signed)));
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
    use finch_mir::{MirBuilder, Rvalue, Span};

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

    /// Codegen expands an inline operation into calls of other functions, so
    /// the object names those and never the operation. A join was once
    /// imported under its own name as well, which a runtime had to export.
    #[test]
    fn an_inline_operation_is_expanded_and_never_imported() {
        let mut mir = MirModule::new("join");
        let mut main = MirBuilder::new_function(
            mir.next_func_id(),
            "finch_main",
            vec![],
            MirType::Void,
            Span::DUMMY,
        );
        main.func_mut().is_cancellable = false;
        let next = main.new_block();
        main.call(
            MirCallee::runtime(symbols::RT_TASK_JOIN),
            vec![Operand::const_i64(0)],
            None,
            next,
            None,
            None,
            false,
            Span::DUMMY,
        );
        main.switch_to_block(next);
        main.ret(Span::DUMMY);
        mir.entry_fn = Some(mir.add_function(main.finish()));

        let object = match crate::CodegenOptions::host()
            .and_then(|options| crate::compile_module(&mir, &options))
        {
            Ok(object) => object.object_bytes,
            Err(error) => panic!("{error}"),
        };
        let names = |name: &str| {
            object
                .windows(name.len())
                .any(|bytes| bytes == name.as_bytes())
        };
        assert!(symbols::is_inline(symbols::RT_TASK_JOIN));
        assert!(!names(symbols::RT_TASK_JOIN));
        assert!(names(symbols::RT_PAR_CLAIM));
        assert!(names(symbols::RT_PAR_JOIN_OWNED));
    }
}
