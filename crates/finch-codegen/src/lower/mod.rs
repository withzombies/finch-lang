//! MIR-to-Cranelift lowering orchestrator (`mod.rs`, `func.rs`, `rvalue.rs`, `stmt.rs`, `term.rs`).
//!
//! Declaration order fixes symbol ids before deterministic callee-first lowering.
//! 1. Declare all MIR functions, runtime imports, foreign imports, and static
//!    descriptors (`TypeDesc`, `WitnessTable`, closure envs) upfront.
//! 2. Lower each `MirFunction` with `FunctionBuilder`. Other threads verify its
//!    CLIF IR once with `cranelift_codegen::verify_function` and compile it
//!    (`stack.rs`) while this one lowers the next function.
//! 3. Optionally emit the C `main` entry point and trampoline.
//! 4. Write all of it to the object file in the order of its declaration, on
//!    this thread (`code_module.rs`).

mod actor;
mod builtins;
pub(crate) mod callback;
mod captures;
pub(crate) mod code_module;
mod debug;
mod elements;
pub(crate) mod emit;
mod entry;
pub(crate) mod func;
mod imports;
mod report;
mod rust_bridge;
mod rvalue;
mod stack;
mod stmt;
mod strings;
mod term;
mod traps;
pub(crate) mod walk;
mod workers;

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::thread::scope;

use cranelift_module::{DataDescription, DataId, FuncId as ClifFuncId, Linkage, Module};
use finch_abi::{SupportedTarget, symbols};
use finch_mir::{
    FuncId, MirCallee, MirFunction, MirModule, MirType, Operand, Rvalue, StatementKind,
    TerminatorKind,
};

use self::entry::{EntryFunction, PackedList, RuntimeStart, emit_entry};
use crate::abi::{EntryMode, FuncAbi, compute_func_abi};
use crate::descriptors::{DescriptorTable, Emitter};
use crate::error::CodegenError;
use crate::isa::{OptLevel, build_isa, default_call_conv, object_module};
use crate::layout::{LayoutCache, PTR_ALIGN, PTR_SIZE};
use crate::lower::code_module::CodeModule;
use crate::lower::emit::ClifOutput;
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
    /// One byte for each place that a test can come to.
    Marks,
}

/// Shared module-level compilation state passed into function lowering.
pub struct ModuleCodegen<'a> {
    pub mir: &'a MirModule,
    pub(crate) object_module: CodeModule<'a>,
    pub target: SupportedTarget,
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
    /// Subset of `extern_funcs` whose rows say that they name their caller
    /// (`finch_abi::traps::names_caller`), maintained incrementally so `emit_function` avoids rebuilding it per body.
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
    /// The linker's names of the packed files that the code uses. The code has
    /// the index of each, and `main` gives the runtime their addresses. A program
    /// is always compiled as a whole, with its libraries, so it has one list.
    packed_files: Vec<String>,
    par_thunk_entries: HashMap<FuncId, term::ParThunkEntry>,
    /// What frees the box of an error that a scope received, by its type.
    error_cleanups: HashMap<MirType, ClifFuncId>,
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
            packed_files: Vec::new(),
            par_thunk_entries: HashMap::new(),
            error_cleanups: HashMap::new(),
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
            let runtime = if options.entry_mode == EntryMode::RuntimeMain {
                Some(RuntimeStart {
                    main: self.ensure_known_runtime_import(symbols::RT_RUNTIME_MAIN)?,
                    hash_seed: options.hash_seed,
                })
            } else {
                None
            };
            let packed = self.packed_list()?;
            let entry = EntryFunction {
                id: self.func_ids[&entry_fid],
                abi: &self.func_abis[&entry_fid],
                return_ty: &self.mir.functions[entry_fid.index()].return_ty,
            };
            emit_entry(
                &mut self.object_module,
                self.target,
                entry,
                packed,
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

    /// The place of packed files in the program's list, by their linker name.
    fn packed_index(&mut self, symbol: &str) -> usize {
        let known = self.packed_files.iter().position(|known| known == symbol);
        known.unwrap_or_else(|| {
            self.packed_files.push(symbol.to_owned());
            self.packed_files.len() - 1
        })
    }

    /// Define the list of the packed files, after all code that asks for an index.
    fn packed_list(&mut self) -> Result<Option<PackedList>, CodegenError> {
        if self.packed_files.is_empty() {
            return Ok(None);
        }
        let count = self.packed_files.len();
        let mut tables = Vec::with_capacity(count);
        for (index, symbol) in self.packed_files.iter().enumerate() {
            let table = self
                .object_module
                .declare_data(symbol, Linkage::Import, false, false)?;
            tables.push((index * PTR_SIZE, table));
        }
        let bytes = vec![0; count * PTR_SIZE];
        let list = emit::constant(
            &mut self.object_module,
            None,
            PTR_ALIGN,
            bytes,
            &[],
            &tables,
        )?;
        Ok(Some(PackedList {
            start: self.ensure_known_runtime_import(symbols::RT_PACKED_FILES)?,
            list,
            count,
        }))
    }

    /// Storage for the whole process that starts empty: a word, or all marks.
    fn module_slot(&mut self, slot: ModuleSlot) -> Result<DataId, CodegenError> {
        if let Some(&cell) = self.module_slots.get(&slot) {
            return Ok(cell);
        }
        let cell = self.object_module.declare_anonymous_data(true, false)?;
        let mut data = DataDescription::new();
        data.set_align(PTR_ALIGN as u64);
        data.define_zeroinit(match slot {
            ModuleSlot::State(_) | ModuleSlot::Constant(_) => PTR_SIZE,
            ModuleSlot::Marks => self.mir.marks as usize,
        });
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
        find: impl FnOnce(
            &mut DescriptorTable,
            &mut Emitter<'_, '_, '_>,
        ) -> Result<DataId, CodegenError>,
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

    /// Resolves the concrete [`MirType`] of an [`Operand`] in `mir_fn`.
    pub fn operand_ty(&self, mir_fn: &MirFunction, op: &Operand) -> MirType {
        self.mir.operand_ty(mir_fn, op).unwrap_or(MirType::Void)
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
