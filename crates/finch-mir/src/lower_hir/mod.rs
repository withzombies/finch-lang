//! Typed HIR (`finch_sema::TypedPackage`) to verified MIR (`MirModule`) lowering.
//!
//! Translates `finch-sema`'s typed HIR into monomorphized basic-block MIR, runs
//! the canonical MIR optimization and ownership pipeline (`cursor_sroa` ->
//! `arc_elaborate` -> `handoff`), and verifies every function with `verify_module`.

mod actors;
mod assignment;
mod branches;
mod builtin_traits;
pub(crate) mod builtins;
mod check_parts;
mod checks;
pub(crate) mod closures;
mod codec_errors;
mod codec_methods;
pub(crate) mod codecs;
mod cycles;
mod derived;
mod equality;
pub(crate) mod expr;
mod floats;
pub(crate) mod fn_lower;
mod formatting;
mod handed;
mod harness;
mod hashing;
mod inline;
mod inspect;
mod integer_codecs;
mod iteration;
mod keys;
pub(crate) mod monomorphize;
mod numeric;
mod ordering;
mod owners;
pub(crate) mod pattern;
mod prelude_text;
mod rebuild;
mod records;
mod search;
mod steps;
pub(crate) mod stmt;
mod tail;
mod text;
pub(crate) mod types;
mod updates;
mod value_codecs;
mod waits;
mod witness;

use std::collections::{HashMap, HashSet, VecDeque};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};
use finch_sema::{
    DefId, HirClass, HirConformance, HirEnum, HirFunction, HirImpl, HirModuleLet, HirStruct,
    HirTrait, Ty, TypeParamId, TypedPackage,
};

use crate::ir::{
    ClassId, EnumId, FuncId, MirFunction, MirModule, MirType, OpaqueId, Operand, StructId,
    WitnessTableId,
};
use crate::passes::{Borrow, PipelineOptions, run_module_passes};

use fn_lower::FnLowerer;
use monomorphize::{MonoKey, PendingMono};

/// Configuration flags controlling HIR-to-MIR lowering and optimization passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LowerOptions {
    /// Emit `assert` checks (in addition to always-checked `precondition` and arithmetic).
    pub debug_assertions: bool,
    /// Run MIR optimization passes (such as cursor SROA and last-use move elision).
    pub optimize: bool,
    /// Lend arguments to functions that do not keep them, instead of counting
    /// a reference for each call.
    pub borrow: Borrow,
    /// Generate `@Test` harness entry point instead of user `main()`.
    pub test_mode: bool,
}

impl Default for LowerOptions {
    fn default() -> Self {
        Self {
            debug_assertions: true,
            optimize: true,
            borrow: Borrow::All,
            test_mode: false,
        }
    }
}

/// Indexed view of all HIR declarations across a [`TypedPackage`] plus
/// monomorphization caches and the target [`MirModule`].
pub(crate) struct LowerCtx<'pkg> {
    pub package: &'pkg TypedPackage,
    pub options: LowerOptions,
    pub module: MirModule,
    pub diagnostics: DiagnosticBag,

    // Indexed HIR declarations
    pub structs: HashMap<DefId, &'pkg HirStruct>,
    pub classes: HashMap<DefId, &'pkg HirClass>,
    pub enums: HashMap<DefId, &'pkg HirEnum>,
    pub traits: HashMap<DefId, &'pkg HirTrait>,
    pub functions: HashMap<DefId, &'pkg HirFunction>,
    conformances_by_trait: HashMap<DefId, Vec<&'pkg HirConformance>>,
    pub func_owner_impl: HashMap<DefId, &'pkg HirImpl>,
    pub module_lets: HashMap<DefId, &'pkg HirModuleLet>,

    // Type monomorphization caches
    pub struct_cache: HashMap<(DefId, Vec<Ty>), StructId>,
    pub enum_cache: HashMap<(DefId, Vec<Ty>), EnumId>,
    pub class_cache: HashMap<(DefId, Vec<Ty>), ClassId>,
    // A reference has a fixed layout. Fill its target after the current
    // class, keeping long linked chains off the native call stack.
    pending_classes: Option<Vec<(ClassId, Ty)>>,
    pub opaque_cache: HashMap<(DefId, Vec<Ty>), OpaqueId>,
    pub range_struct_cache: HashMap<(bool, MirType), StructId>,
    pub string_view_struct: Option<StructId>,
    pub range_cursor_class: HashMap<(bool, MirType), ClassId>,
    pub array_cursor_class: HashMap<MirType, ClassId>,
    pub snapshot_cursor_class: HashMap<Ty, ClassId>,
    /// For each source of a stream, the functions that open a cursor and step it.
    pub stream_positions: HashMap<Ty, (FuncId, FuncId)>,
    pub mutable_box_class: HashMap<MirType, ClassId>,
    optional_mir: HashMap<MirType, EnumId>,
    pub mutex_box_class: HashMap<MirType, ClassId>,
    pub hasher_class: Option<ClassId>,
    pub listener_box_class: Option<ClassId>,
    pub stream_cursor_opaque: Option<OpaqueId>,
    pub pool_opaque: Option<OpaqueId>,
    pub closure_env_class: HashMap<Vec<(MirType, bool)>, ClassId>,

    // Function & witness table monomorphization caches
    pub mono_funcs: HashMap<MonoKey, FuncId>,
    pub worklist: VecDeque<PendingMono>,
    pending_keys: VecDeque<(MirType, Ty)>,
    /// See [`Self::hash_step`].
    hash_steps: HashMap<Ty, FuncId>,
    pending_hash_steps: VecDeque<(FuncId, Ty)>,
    /// Keys whose hashing and equality never run handwritten code.
    derived_keys: HashSet<MirType>,
    pub witness_cache: HashMap<(Vec<DefId>, Ty), WitnessTableId>,
    pub next_synthetic_id: u32,
    /// `scope.spawn` calls that end the body of their `withScope`.
    pub last_spawns: HashSet<Span>,
    /// The function being lowered, for errors that know no better place.
    current_function: Span,
}

impl<'pkg> LowerCtx<'pkg> {
    /// Records an internal MIR lowering diagnostic instead of panicking on an unexpected HIR shape.
    pub(crate) fn emit_internal_error(&mut self, message: impl Into<String>, span: Span) {
        let msg = message.into();
        let span = if span.is_dummy() {
            self.current_function
        } else {
            span
        };
        let mut diag =
            Diagnostic::error(format!("internal MIR lowering error: {msg}")).with_code("E9001");
        if !span.is_dummy() {
            diag = diag.with_primary_label(span, msg);
        }
        self.diagnostics.emit(diag);
    }

    pub fn new(package: &'pkg TypedPackage, options: LowerOptions) -> Self {
        let mut structs = HashMap::new();
        let mut classes = HashMap::new();
        let mut enums: HashMap<_, _> = package
            .prelude_enums
            .iter()
            .map(|decl| (decl.def_id, decl))
            .collect();
        let mut traits = HashMap::new();
        let mut functions = HashMap::new();
        let mut func_owner_impl = HashMap::new();
        let mut module_lets = HashMap::new();
        let mut conformances_by_trait = HashMap::new();
        for conf in &package.conformances {
            conformances_by_trait
                .entry(conf.trait_def)
                .or_insert_with(Vec::new)
                .push(conf);
        }

        for hmod in package.modules.values() {
            for s in &hmod.structs {
                structs.insert(s.def_id, s);
            }
            for c in &hmod.classes {
                classes.insert(c.def_id, c);
            }
            for e in &hmod.enums {
                enums.insert(e.def_id, e);
            }
            for t in &hmod.traits {
                traits.insert(t.def_id, t);
            }
            for imp in &hmod.impls {
                for m in &imp.methods {
                    func_owner_impl.insert(m.def_id, imp);
                }
            }
            for f in hmod.callables() {
                functions.insert(f.def_id, f);
            }
            for ml in &hmod.module_lets {
                module_lets.insert(ml.def_id, ml);
            }
        }

        Self {
            package,
            options,
            module: MirModule {
                rust_functions: package.rust_functions.clone(),
                ..MirModule::new(package.package_name.clone())
            },
            diagnostics: DiagnosticBag::new(),
            structs,
            classes,
            enums,
            traits,
            functions,
            conformances_by_trait,
            func_owner_impl,
            module_lets,
            struct_cache: HashMap::new(),
            enum_cache: HashMap::new(),
            class_cache: HashMap::new(),
            pending_classes: None,
            opaque_cache: HashMap::new(),
            range_struct_cache: HashMap::new(),
            string_view_struct: None,
            range_cursor_class: HashMap::new(),
            array_cursor_class: HashMap::new(),
            snapshot_cursor_class: HashMap::new(),
            stream_positions: HashMap::new(),
            mutable_box_class: HashMap::new(),
            optional_mir: HashMap::new(),
            mutex_box_class: HashMap::new(),
            hasher_class: None,
            listener_box_class: None,
            stream_cursor_opaque: None,
            pool_opaque: None,
            closure_env_class: HashMap::new(),
            mono_funcs: HashMap::new(),
            worklist: VecDeque::new(),
            pending_keys: VecDeque::new(),
            hash_steps: HashMap::new(),
            pending_hash_steps: VecDeque::new(),
            derived_keys: HashSet::new(),
            witness_cache: HashMap::new(),
            next_synthetic_id: 0,
            last_spawns: HashSet::new(),
            current_function: Span::DUMMY,
        }
    }

    pub fn fresh_synthetic_id(&mut self) -> u32 {
        let id = self.next_synthetic_id;
        self.next_synthetic_id += 1;
        id
    }

    /// Reserves a slot in `module.functions` with a placeholder `MirFunction` so
    /// mutually recursive functions can reference each other's `FuncId` before
    /// their bodies are lowered.
    pub fn reserve_func(
        &mut self,
        symbol: impl Into<String>,
        params: Vec<(Option<String>, MirType, Span)>,
        ret_ty: MirType,
        span: Span,
    ) -> FuncId {
        let id = self.module.next_func_id();
        let f = MirFunction::new(id, symbol, params, ret_ty, span);
        self.module.add_function(f)
    }

    /// Takes a reserved `MirFunction` out of `module.functions` without cloning
    /// it, leaving a lightweight empty placeholder until the caller writes
    /// `builder.finish()` back into `module.functions[id.index()]`.
    pub fn take_builder(&mut self, id: FuncId) -> crate::builder::MirBuilder {
        let placeholder = MirFunction::new(id, "", Vec::new(), MirType::Void, Span::DUMMY);
        let func = std::mem::replace(&mut self.module.functions[id.index()], placeholder);
        crate::builder::MirBuilder::new(func)
    }

    /// Writes the body of a reserved function with a lowerer of its own.
    /// `body` gives the value to return. If it leaves the last block open, the
    /// function returns there, so a body that has set the return place itself
    /// or returns nothing gives `None`.
    pub(super) fn define_with(
        &mut self,
        id: FuncId,
        cancellable: bool,
        subst: HashMap<TypeParamId, Ty>,
        self_ty: Option<Ty>,
        ret: Ty,
        body: impl FnOnce(&mut FnLowerer<'_, 'pkg>) -> Option<Operand>,
    ) {
        let mut b = self.take_builder(id);
        b.func_mut().is_cancellable = cancellable;
        let span = b.func().span;
        let mut f = FnLowerer::new(self, b, subst, self_ty, ret, false);
        let result = body(&mut f);
        if f.is_live() {
            f.emit_return(result, span);
        }
        let finished = f.finish();
        self.module.functions[id.index()] = finished;
    }

    fn conformances_for(
        &self,
        trait_def: DefId,
    ) -> impl Iterator<Item = &'pkg HirConformance> + '_ {
        self.conformances_by_trait
            .get(&trait_def)
            .into_iter()
            .flatten()
            .copied()
    }

    fn implementation(&self, conf: &HirConformance, requirement: DefId) -> Option<DefId> {
        let key = match self.functions.get(&requirement) {
            Some(method) => &method.callable_key,
            None => {
                &self
                    .package
                    .prelude_requirements
                    .get(&requirement)?
                    .callable_key
            }
        };
        conf.method_impls.get(key).copied()
    }

    /// Whether `method` is the `visitFields` that comes with a synthesized
    /// `decode`. It has an id of its own in each type.
    fn lists_fields(&self, method: DefId) -> bool {
        let declared = finch_sema::WellKnown::DecodeVisitFieldsMethod.def_id();
        let key = self.package.prelude_requirements.get(&declared);
        let key = key.map(|requirement| &requirement.callable_key);
        self.functions.get(&method).is_some_and(|f| {
            f.trait_def == Some(finch_sema::WellKnown::Decode.def_id())
                && key == Some(&f.callable_key)
        })
    }

    /// The implementation whose head and conditions fit. A type can have a
    /// built-in one while a declared one for every `T: A` does not apply.
    fn find_conformance(
        &self,
        concrete_ty: &Ty,
        trait_def: DefId,
    ) -> Option<(&'pkg HirConformance, HashMap<TypeParamId, Ty>)> {
        let (conf, subst) = self.match_conformance(concrete_ty, trait_def)?;
        let unconditional = conf.where_predicates.is_empty()
            && conf.generics.iter().all(|param| param.bounds.is_empty());
        (unconditional || self.implicit_conformance(concrete_ty, trait_def).is_some())
            .then_some((conf, subst))
    }

    /// Sema rejects overlaps, so at most one head fits. Reuse its structural
    /// matcher so repeated parameters agree. An associated type is read
    /// without the conditions, because a condition can name that type.
    fn match_conformance(
        &self,
        concrete_ty: &Ty,
        trait_def: DefId,
    ) -> Option<(&'pkg HirConformance, HashMap<TypeParamId, Ty>)> {
        self.conformances_for(trait_def).find_map(|conf| {
            finch_sema::traits::match_conformance_head(&conf.target_ty, concrete_ty)
                .map(|subst| (conf, subst))
        })
    }

    /// Sanitizes a type or symbol name into a deterministic linker-friendly identifier fragment.
    pub fn mangle_ty(&self, ty: &Ty) -> String {
        let raw = self.package.display_ty(ty);
        raw.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    }
}

/// The final, verified output of lowering. Read access preserves the guarantee.
/// Taking the module out to edit it discards the guarantee.
#[derive(Debug)]
pub struct VerifiedModule(MirModule);

impl VerifiedModule {
    pub fn as_module(&self) -> &MirModule {
        &self.0
    }

    pub fn into_module(self) -> MirModule {
        self.0
    }
}

/// Lowers a type-checked [`TypedPackage`] into a verified [`MirModule`].
pub fn lower_typed_package(
    package: &TypedPackage,
    options: &LowerOptions,
) -> Result<VerifiedModule, DiagnosticBag> {
    let mut ctx = LowerCtx::new(package, *options);

    // 1. Enqueue roots (main or @Test harness) and all reachable functions/methods/witnesses.
    ctx.lower_roots();
    ctx.drain_worklist();
    loop {
        if let Some((mir_ty, ty)) = ctx.pending_keys.pop_front() {
            ctx.lower_key_callbacks(mir_ty, &ty);
        } else if let Some((step, ty)) = ctx.pending_hash_steps.pop_front() {
            ctx.lower_hash_step(step, &ty);
        } else {
            break;
        }
        ctx.drain_worklist();
    }

    ctx.fill_places();

    if ctx.diagnostics.has_errors() {
        return Err(ctx.diagnostics);
    }

    cycles::specialize(&mut ctx.module);
    ctx.disambiguate_symbols();
    let passes = PipelineOptions {
        optimize: options.optimize,
        borrow: options.borrow,
    };
    if let Err(errors) = run_module_passes(&mut ctx.module, passes) {
        for err in errors {
            ctx.diagnostics.emit(err.to_diagnostic());
        }
        return Err(ctx.diagnostics);
    }
    Ok(VerifiedModule(ctx.module))
}
