//! Typed HIR (`finch_sema::TypedPackage`) to verified MIR (`MirModule`) lowering.
//!
//! Translates `finch-sema`'s typed HIR into monomorphized basic-block MIR, runs
//! the canonical MIR optimization and ownership pipeline (`cursor_sroa` ->
//! `arc_elaborate` -> `handoff`), and verifies every function with `verify_module`.

pub(crate) mod builtins;
pub(crate) mod closures;
pub(crate) mod codecs;
pub(crate) mod expr;
pub(crate) mod fn_lower;
pub(crate) mod monomorphize;
pub(crate) mod pattern;
pub(crate) mod stmt;
pub(crate) mod types;

use std::collections::{BTreeMap, HashMap, VecDeque};

use finch_diagnostics::{DiagnosticBag, Span};
use finch_sema::{
    DefId, HirClass, HirConformance, HirEnum, HirFunction, HirImpl, HirModuleLet, HirStruct,
    HirTrait, Ty, TypedPackage, WellKnown,
};

use crate::ir::{
    ClassId, EnumId, FuncId, MirFunction, MirModule, MirType, OpaqueId, StructId, WitnessTableId,
};
use crate::passes::{run_arc_elaboration, run_cursor_sroa, run_handoff_lowering};
use crate::verify::verify_module;

use monomorphize::{MonoKey, PendingMono};

/// Configuration flags controlling HIR-to-MIR lowering and optimization passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LowerOptions {
    /// Emit `assert` checks (in addition to always-checked `precondition` and arithmetic).
    pub debug_assertions: bool,
    /// Run MIR optimization passes (such as cursor SROA and last-use move elision).
    pub optimize: bool,
    /// Generate `@Test` harness entry point instead of user `main()`.
    pub test_mode: bool,
}

impl Default for LowerOptions {
    fn default() -> Self {
        Self {
            debug_assertions: true,
            optimize: true,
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
    pub impls: Vec<&'pkg HirImpl>,
    pub functions: HashMap<DefId, &'pkg HirFunction>,
    pub func_owner_impl: HashMap<DefId, &'pkg HirImpl>,
    pub computed_props: HashMap<DefId, (&'pkg finch_sema::hir::HirComputedProp, DefId, bool)>,
    pub module_lets: HashMap<DefId, &'pkg HirModuleLet>,

    // Type monomorphization caches
    pub struct_cache: HashMap<(DefId, Vec<Ty>), StructId>,
    pub enum_cache: HashMap<(DefId, Vec<Ty>), EnumId>,
    pub class_cache: HashMap<(DefId, Vec<Ty>), ClassId>,
    pub opaque_cache: HashMap<(DefId, Vec<Ty>), OpaqueId>,
    pub range_struct_cache: HashMap<(bool, MirType), StructId>,
    pub string_view_struct: Option<StructId>,
    pub range_cursor_class: HashMap<bool, ClassId>,
    pub array_cursor_class: HashMap<MirType, ClassId>,
    pub mutable_box_class: HashMap<MirType, ClassId>,
    pub mutex_box_class: HashMap<MirType, ClassId>,
    pub hasher_class: Option<ClassId>,
    pub listener_box_class: Option<ClassId>,
    pub stream_cursor_opaque: Option<OpaqueId>,
    pub pool_opaque: Option<OpaqueId>,
    pub closure_env_class: HashMap<Vec<MirType>, ClassId>,

    // Function & witness table monomorphization caches
    pub mono_funcs: HashMap<MonoKey, FuncId>,
    pub worklist: VecDeque<PendingMono>,
    pub witness_cache: HashMap<(DefId, Ty), WitnessTableId>,
    pub next_synthetic_id: u32,
}

impl<'pkg> LowerCtx<'pkg> {
    pub fn new(package: &'pkg TypedPackage, options: LowerOptions) -> Self {
        let mut structs = HashMap::new();
        let mut classes = HashMap::new();
        let mut enums = HashMap::new();
        let mut traits = HashMap::new();
        let mut impls = Vec::new();
        let mut functions = HashMap::new();
        let mut func_owner_impl = HashMap::new();
        let mut computed_props = HashMap::new();
        let mut module_lets = HashMap::new();

        for hmod in package.modules.values() {
            for s in &hmod.structs {
                structs.insert(s.def_id, s);
                for p in &s.computed_props {
                    computed_props.insert(p.def_id, (p, s.def_id, false));
                }
            }
            for c in &hmod.classes {
                classes.insert(c.def_id, c);
                for p in &c.computed_props {
                    computed_props.insert(p.def_id, (p, c.def_id, true));
                }
            }
            for e in &hmod.enums {
                enums.insert(e.def_id, e);
            }
            for t in &hmod.traits {
                traits.insert(t.def_id, t);
                for m in &t.methods {
                    functions.insert(m.def_id, m);
                }
            }
            for imp in &hmod.impls {
                impls.push(imp);
                for m in &imp.methods {
                    functions.insert(m.def_id, m);
                    func_owner_impl.insert(m.def_id, imp);
                }
            }
            for f in &hmod.functions {
                functions.insert(f.def_id, f);
            }
            for ml in &hmod.module_lets {
                module_lets.insert(ml.def_id, ml);
            }
        }

        Self {
            package,
            options,
            module: MirModule::new(package.package_name.clone()),
            diagnostics: DiagnosticBag::new(),
            structs,
            classes,
            enums,
            traits,
            impls,
            functions,
            func_owner_impl,
            computed_props,
            module_lets,
            struct_cache: HashMap::new(),
            enum_cache: HashMap::new(),
            class_cache: HashMap::new(),
            opaque_cache: HashMap::new(),
            range_struct_cache: HashMap::new(),
            string_view_struct: None,
            range_cursor_class: HashMap::new(),
            array_cursor_class: HashMap::new(),
            mutable_box_class: HashMap::new(),
            mutex_box_class: HashMap::new(),
            hasher_class: None,
            listener_box_class: None,
            stream_cursor_opaque: None,
            pool_opaque: None,
            closure_env_class: HashMap::new(),
            mono_funcs: HashMap::new(),
            worklist: VecDeque::new(),
            witness_cache: HashMap::new(),
            next_synthetic_id: 0,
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

    /// Looks up a matching conformance for `(concrete_ty, trait_def)`.
    pub fn find_conformance(
        &self,
        concrete_ty: &Ty,
        trait_def: DefId,
    ) -> Option<&'pkg HirConformance> {
        // Exact match first.
        if let Some(c) = self
            .package
            .conformances
            .iter()
            .find(|c| c.trait_def == trait_def && c.target_ty == *concrete_ty)
        {
            return Some(c);
        }
        // Generic nominal match (same nominal DefId or built-in container shape).
        for c in &self.package.conformances {
            if c.trait_def != trait_def {
                continue;
            }
            if types::ty_matches_pattern(&c.target_ty, concrete_ty) {
                return Some(c);
            }
        }
        None
    }

    /// Finds the `Drop.drop` method `DefId` for a nominal class `DefId`, if any.
    pub fn find_drop_method(&self, class_def: DefId) -> Option<(&'pkg HirConformance, DefId)> {
        let drop_trait = WellKnown::Drop.def_id();
        for c in &self.package.conformances {
            if c.trait_def == drop_trait
                && c.target_ty.nominal_def() == Some(class_def)
                && let Some(&mdef) = c.method_impls.values().next()
            {
                return Some((c, mdef));
            }
        }
        for imp in &self.impls {
            if imp.trait_def == Some(drop_trait)
                && imp.target_ty.nominal_def() == Some(class_def)
                && let Some(m) = imp.methods.first()
            {
                // Fallback synthetic lookup without conformance.
                if let Some(c) = self.package.conformances.iter().find(|c| {
                    c.trait_def == drop_trait && c.target_ty.nominal_def() == Some(class_def)
                }) {
                    return Some((c, m.def_id));
                }
            }
        }
        None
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

/// Lowers a type-checked [`TypedPackage`] into a verified [`MirModule`].
pub fn lower_typed_package(
    package: &TypedPackage,
    options: &LowerOptions,
) -> Result<MirModule, DiagnosticBag> {
    let mut ctx = LowerCtx::new(package, *options);

    // 1. Enqueue roots (main or @Test harness) and all reachable functions/methods/witnesses.
    ctx.lower_roots();
    ctx.drain_worklist();

    if ctx.diagnostics.has_errors() {
        return Err(ctx.diagnostics);
    }

    // 2. Run canonical MIR passes on every lowered function (`cursor_sroa` -> `arc_elaborate` -> `handoff`).
    let fn_count = ctx.module.functions.len();
    for idx in 0..fn_count {
        let mut func = std::mem::replace(
            &mut ctx.module.functions[idx],
            MirFunction::new(
                FuncId::new(idx as u32),
                "",
                Vec::new(),
                MirType::Void,
                Span::DUMMY,
            ),
        );
        if options.optimize {
            let _ = run_cursor_sroa(&ctx.module, &mut func);
        }
        let _ = run_arc_elaboration(&ctx.module, &mut func);
        let _ = run_handoff_lowering(&ctx.module, &mut func);
        ctx.module.functions[idx] = func;
    }

    // 3. Formally verify the entire MIR module before handing off to codegen.
    if let Err(errors) = verify_module(&ctx.module) {
        for err in errors {
            ctx.diagnostics.emit(err.to_diagnostic());
        }
        return Err(ctx.diagnostics);
    }

    if ctx.diagnostics.has_errors() {
        return Err(ctx.diagnostics);
    }

    // Keep deterministic ordering of any extra state; return verified MirModule.
    let _ = BTreeMap::<(), ()>::new();
    Ok(ctx.module)
}
