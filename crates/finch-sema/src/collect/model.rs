//! What the compiler records for each kind of declaration.

use std::borrow::Cow;
use std::collections::HashMap;

use finch_diagnostics::Span;
use finch_syntax::ast::{Block, Expr, Path, TestOptions, TypeDeclKind};

use super::SemaContext;
use super::types::generic_args;
use crate::hir::{
    ConstValue, FuncKind, HirEnum, HirGenericParam, HirWherePredicate, Memberwise, TypeFacts, Vis,
};
use crate::ids::{CallableKey, DefId, ModuleId, PackageId};
use crate::infer::Cause;
use crate::ty::Ty;

/// Classification of a collected declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DefKind {
    Struct,
    Class,
    Enum,
    Opaque,
    Trait,
    TypeAlias,
    AssocType,
    FreeFunc,
    InherentMethod,
    StaticMethod,
    Init,
    TraitMethod,
    TraitImplMethod,
    SynthesizedInit,
    SynthesizedCopy,
    ComputedProp,
    ModuleLet,
    ExternalFunc,
    ExternalMethod,
}

impl FuncKind {
    /// The classification of the declaration behind a callable of this kind.
    /// A function or method of an external module keeps its own kind.
    pub(crate) fn def_kind(self, external: bool) -> DefKind {
        match self {
            Self::Free if external => DefKind::ExternalFunc,
            Self::Free => DefKind::FreeFunc,
            Self::InherentMethod if external => DefKind::ExternalMethod,
            Self::InherentMethod => DefKind::InherentMethod,
            Self::StaticMethod => DefKind::StaticMethod,
            Self::Init => DefKind::Init,
            Self::TraitRequirement | Self::TraitDefault => DefKind::TraitMethod,
            Self::TraitImplMethod | Self::SynthesizedTraitMethod => DefKind::TraitImplMethod,
            Self::SynthesizedInit => DefKind::SynthesizedInit,
            Self::SynthesizedCopy => DefKind::SynthesizedCopy,
        }
    }
}

/// Core metadata about any declaration in [`SemaContext`].
#[derive(Debug, Clone)]
pub struct DefInfo {
    pub id: DefId,
    pub module_id: ModuleId,
    pub package_id: PackageId,
    pub name: String,
    pub vis: Vis,
    pub kind: DefKind,
    pub span: Span,
    /// The name inside `span`, or `span` when no source spells it.
    pub name_span: Span,
}

/// Collected parameter signature.
#[derive(Debug, Clone)]
pub struct ParamSig {
    pub ext_label: Option<String>,
    pub int_name: String,
    pub ty: Ty,
    pub is_sending: bool,
    pub is_variadic: bool,
    pub default_expr: Option<Expr>,
    pub default_const: Option<ConstValue>,
    pub span: Span,
}

impl ParamSig {
    /// Whether a call may leave this argument out.
    pub fn has_default(&self) -> bool {
        self.default_expr.is_some() || self.default_const.is_some()
    }

    /// A required parameter that keeps the caller's ownership.
    pub(super) fn new(ext_label: Option<String>, int_name: String, ty: Ty, span: Span) -> Self {
        Self {
            ext_label,
            int_name,
            ty,
            is_sending: false,
            is_variadic: false,
            default_expr: None,
            default_const: None,
            span,
        }
    }
}

/// Bodies live only for the checking passes. All parsed blocks borrow the
/// loader's syntax tree. Generated test wrappers and trait property readers
/// own their blocks.
/// Keeping this table outside the signatures also lets the editor retain
/// symbol information without retaining a second copy of the syntax tree.
#[derive(Default)]
pub struct FunctionBodies<'src> {
    pub(super) blocks: HashMap<DefId, Cow<'src, Block>>,
}

impl<'src> FunctionBodies<'src> {
    pub(super) fn record(&mut self, id: DefId, body: Option<&'src Block>) {
        if let Some(body) = body {
            self.blocks.insert(id, Cow::Borrowed(body));
        }
    }

    pub fn get(&self, id: DefId) -> Option<&Block> {
        self.blocks.get(&id).map(AsRef::as_ref)
    }
}

/// Signature used by call resolution. Cloning it never copies the callee body.
#[derive(Debug, Clone)]
pub struct FuncSig {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub package_id: PackageId,
    pub kind: FuncKind,
    pub name: String,
    pub callable_key: CallableKey,
    pub vis: Vis,
    pub is_test: bool,
    pub test_options: TestOptions,
    pub is_static: bool,
    pub owner_def: Option<DefId>,
    pub owner_ty: Option<Ty>,
    pub trait_def: Option<DefId>,
    pub impl_id: Option<DefId>,
    pub generics: Vec<HirGenericParam>,
    pub where_predicates: Vec<HirWherePredicate>,
    pub params: Vec<ParamSig>,
    pub ret_ty: Ty,
    /// Includes compiler-provided defaults that have no Finch syntax.
    pub has_body: bool,
    pub is_external_ffi: bool,
    pub ffi_c_symbol: Option<String>,
    pub ffi_is_blocking: bool,
    pub span: Span,
}

impl FuncSig {
    /// A private instance callable without an owner, generics or a body.
    pub(crate) fn new(
        def_id: DefId,
        (module_id, package_id): (ModuleId, PackageId),
        kind: FuncKind,
        name: &str,
        params: Vec<ParamSig>,
        ret_ty: Ty,
        span: Span,
    ) -> Self {
        let labels = params.iter().map(|p| p.ext_label.clone()).collect();
        Self {
            def_id,
            module_id,
            package_id,
            kind,
            name: name.to_owned(),
            callable_key: CallableKey::new(name, labels),
            vis: Vis::Private,
            is_test: false,
            test_options: TestOptions::default(),
            is_static: false,
            owner_def: None,
            owner_ty: None,
            trait_def: None,
            impl_id: None,
            generics: vec![],
            where_predicates: vec![],
            params,
            ret_ty,
            has_body: false,
            is_external_ffi: false,
            ffi_c_symbol: None,
            ffi_is_blocking: false,
            span,
        }
    }

    /// Whether the compiler generated this case of a test that draws values. The
    /// test itself takes a parameter.
    pub(crate) fn is_drawing_case(&self) -> bool {
        self.is_test && self.params.is_empty() && self.test_options.tries.is_some()
    }

    /// A method inherits the type parameters of its impl or trait. Getters
    /// already carry the type parameters and conditions of their type in their own signature.
    pub(crate) fn outer_generics<'a>(&self, ctx: &'a SemaContext) -> &'a [HirGenericParam] {
        if let Some(owner) = self.impl_id.and_then(|id| ctx.impls.get(&id)) {
            &owner.generics
        } else if let Some(tr) = self.trait_def.and_then(|id| ctx.traits.get(&id)) {
            &tr.generics
        } else {
            &[]
        }
    }
}

/// Collected stored field metadata.
#[derive(Debug, Clone)]
pub struct FieldInfo {
    pub index: usize,
    pub name: String,
    pub vis: Vis,
    pub is_var: bool,
    pub is_weak: bool,
    pub ty: Ty,
    pub default_expr: Option<Expr>,
    pub default_const: Option<ConstValue>,
    pub span: Span,
    /// The name inside `span`, or `span` when no source spells it.
    pub name_span: Span,
}

impl FieldInfo {
    /// Whether the declaration gives a value, written or already folded.
    /// An imported field has only the folded one.
    pub fn has_default(&self) -> bool {
        self.default_expr.is_some() || self.default_const.is_some()
    }
}

/// Collected computed property metadata.
#[derive(Debug, Clone)]
pub struct ComputedPropInfo {
    pub def_id: DefId,
    pub owner_def: DefId,
    pub name: String,
    pub vis: Vis,
    pub ty: Ty,
    pub span: Span,
}

impl ComputedPropInfo {
    /// Property lookup uses the field namespace. After resolution, check the
    /// getter exactly like any other zero-argument instance method.
    pub(crate) fn getter_signature(
        self,
        module_id: ModuleId,
        package_id: PackageId,
        owner_ty: &Ty,
        (generics, conditions): (&[HirGenericParam], &[HirWherePredicate]),
    ) -> FuncSig {
        let scope = (module_id, package_id);
        let kind = FuncKind::InherentMethod;
        FuncSig {
            vis: self.vis,
            owner_def: Some(self.owner_def),
            owner_ty: Some(owner_ty.clone()),
            generics: generics.to_vec(),
            where_predicates: conditions.to_vec(),
            has_body: true,
            ..FuncSig::new(
                self.def_id,
                scope,
                kind,
                &self.name,
                vec![],
                self.ty,
                self.span,
            )
        }
    }
}

/// Collected `struct`, `class` or `actor` metadata.
#[derive(Debug, Clone)]
pub struct RecordInfo {
    pub def_id: DefId,
    pub kind: TypeDeclKind,
    pub module_id: ModuleId,
    pub package_id: PackageId,
    pub name: String,
    pub vis: Vis,
    pub generics: Vec<HirGenericParam>,
    pub where_predicates: Vec<HirWherePredicate>,
    pub fields: Vec<FieldInfo>,
    pub computed_props: Vec<ComputedPropInfo>,
    pub synthesized_trait_paths: Vec<Path>,
    /// Absent before synthesis and for a type that gets no generated `init`.
    pub memberwise: Option<Memberwise>,
    pub has_explicit_init: bool,
    pub span: Span,
}

impl RecordInfo {
    pub fn is_actor(&self) -> bool {
        self.kind == TypeDeclKind::Actor
    }

    /// The type inside its own declaration, e.g. `Box<T>`.
    pub(crate) fn self_ty(&self) -> Ty {
        record_ty(self.kind, self.def_id, generic_args(&self.generics))
    }
}

/// The type `def<args>` of a record of this kind.
pub(crate) fn record_ty(kind: TypeDeclKind, def: DefId, args: Vec<Ty>) -> Ty {
    match kind {
        TypeDeclKind::Struct => Ty::Struct { def, args },
        TypeDeclKind::Class | TypeDeclKind::Actor => Ty::Class { def, args },
    }
}

pub use crate::hir::HirEnumCase as EnumCaseInfo;

/// One value that a nominal type stores: a field of a struct or class, or one
/// payload value of an enum case. See [`SemaContext::stored_parts`].
#[derive(Debug, Clone, Copy)]
pub struct StoredPart<'a> {
    pub ty: &'a Ty,
    /// The field, or the case that holds the payload.
    pub span: Span,
    /// Only a class field can be weak.
    pub is_weak: bool,
    /// The name of the field, or of the case that holds the payload.
    pub name: &'a str,
    pub kind: StoredKind,
}

/// Where a [`StoredPart`] is declared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoredKind {
    StructField,
    ClassField,
    Payload,
}

/// Collected `enum` metadata.
#[derive(Debug, Clone)]
pub struct EnumInfo {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub package_id: PackageId,
    pub name: String,
    pub vis: Vis,
    pub generics: Vec<HirGenericParam>,
    pub where_predicates: Vec<HirWherePredicate>,
    pub cases: Vec<EnumCaseInfo>,
    pub synthesized_trait_paths: Vec<Path>,
    pub span: Span,
}

impl From<&EnumInfo> for HirEnum {
    fn from(info: &EnumInfo) -> Self {
        Self {
            def_id: info.def_id,
            module_id: info.module_id,
            name: info.name.clone(),
            vis: info.vis,
            generics: info.generics.clone(),
            where_predicates: info.where_predicates.clone(),
            cases: info.cases.clone(),
            span: info.span,
        }
    }
}

/// Collected opaque handle metadata (built-in runtime or external Rust type).
#[derive(Debug, Clone)]
pub struct OpaqueInfo {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub package_id: PackageId,
    pub name: String,
    pub vis: Vis,
    pub generics: Vec<HirGenericParam>,
    pub facts: TypeFacts,
    pub span: Span,
}

/// Collected `trait` associated type metadata.
#[derive(Debug, Clone)]
pub struct AssocTypeInfo {
    pub def_id: DefId,
    pub name: String,
    pub bounds: Vec<DefId>,
    pub span: Span,
}

/// Collected `trait` metadata.
#[derive(Debug, Clone)]
pub struct TraitInfo {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub package_id: PackageId,
    pub name: String,
    pub vis: Vis,
    pub generics: Vec<HirGenericParam>,
    pub supertraits: Vec<DefId>,
    pub assoc_types: Vec<AssocTypeInfo>,
    pub methods: Vec<DefId>,
    pub span: Span,
}

impl TraitInfo {
    /// The associated type that this trait declares under `name`.
    pub fn assoc_type(&self, name: &str) -> Option<&AssocTypeInfo> {
        self.assoc_types.iter().find(|a| a.name == name)
    }

    /// A trait without type parameters, supertraits or members.
    pub(crate) fn new(
        def_id: DefId,
        (module_id, package_id): (ModuleId, PackageId),
        name: &str,
        vis: Vis,
        span: Span,
    ) -> Self {
        Self {
            def_id,
            module_id,
            package_id,
            name: name.to_owned(),
            vis,
            generics: vec![],
            supertraits: vec![],
            assoc_types: vec![],
            methods: vec![],
            span,
        }
    }
}

/// Collected `typealias` metadata.
#[derive(Debug, Clone)]
pub struct TypeAliasInfo {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub package_id: PackageId,
    pub name: String,
    pub vis: Vis,
    pub generics: Vec<HirGenericParam>,
    pub target: Ty,
    pub span: Span,
}

/// Collected `impl` block metadata (both inherent and conformance).
#[derive(Debug, Clone)]
pub struct ImplInfo {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub package_id: PackageId,
    pub generics: Vec<HirGenericParam>,
    pub trait_def: Option<DefId>,
    pub target_ty: Ty,
    pub target_nominal: Option<DefId>,
    pub where_predicates: Vec<HirWherePredicate>,
    pub methods: Vec<DefId>,
    pub inits: Vec<DefId>,
    pub is_synthesized: bool,
    pub span: Span,
}

/// Collected module-level `let`/`var` binding metadata.
#[derive(Debug, Clone)]
pub struct ModuleLetInfo {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub package_id: PackageId,
    pub name: String,
    pub vis: Vis,
    /// Set for a `static let`, which is not a name of the module.
    pub owner: Option<ConstantOwner>,
    pub is_var: bool,
    pub annotated_ty: Option<Ty>,
    pub ty: Ty,
    pub ast_init: Expr,
    pub const_val: Option<ConstValue>,
    /// Keep the evaluator's reason until the initializer has been resolved.
    /// A direct Atomic or Service constructor may still be accepted.
    pub(crate) const_error: Option<ConstantError>,
    pub span: Span,
}

/// The type of a `static let` and the `impl` that contains it.
#[derive(Debug, Clone, Copy)]
pub struct ConstantOwner {
    pub nominal: DefId,
    pub impl_id: DefId,
}

#[derive(Debug, Clone)]
pub(crate) enum ConstantError {
    Rejected(Span, String, Cause),
    /// A cycle, an expansion error, or a dependency on such a binding.
    Reported,
}

impl ModuleLetInfo {
    pub(crate) fn failed_dependency(&self) -> bool {
        matches!(self.const_error, Some(ConstantError::Reported))
    }
}
