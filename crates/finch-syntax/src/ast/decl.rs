//! Top-level and member declaration AST nodes.

use finch_diagnostics::Span;

use super::{
    Block, Expr, GenericParam, Ident, NodeId, Path, TraitBound, TypeExpr, Visibility, WhereClause,
};

/// A spanned declaration with optional attached `///` doc comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decl {
    pub id: NodeId,
    pub doc: Option<String>,
    pub kind: DeclKind,
    pub span: Span,
}

/// Top-level declaration kinds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeclKind {
    Import(ImportDecl),
    Func(FuncDecl),
    Struct(StructDecl),
    Class(ClassDecl),
    Enum(EnumDecl),
    Trait(TraitDecl),
    Impl(ImplDecl),
    TypeAlias(TypeAliasDecl),
    ModuleLet(ModuleLetDecl),
    Error,
}

impl DeclKind {
    /// The name that a function or a type adds to its module.
    pub fn name(&self) -> Option<&Ident> {
        match self {
            Self::Func(d) => Some(&d.name),
            Self::Struct(d) => Some(&d.name),
            Self::Class(d) => Some(&d.name),
            Self::Enum(d) => Some(&d.name),
            Self::Trait(d) => Some(&d.name),
            Self::TypeAlias(d) => Some(&d.name),
            Self::Import(_) | Self::Impl(_) | Self::ModuleLet(_) | Self::Error => None,
        }
    }
}

/// Module import declaration (`import scores`, `@Test import a.b`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportDecl {
    pub id: NodeId,
    /// Only the bodies of inline tests in this module may use this edge.
    pub is_test: bool,
    pub path: Path,
    pub span: Span,
}

/// External argument label specification on a function or initializer parameter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParamLabel {
    /// External label matches the internal parameter name (`value: Int`).
    SameAsName,
    /// Distinct external label (`withCollection items: [Int]`).
    Explicit(Ident),
    /// Unlabeled positional parameter (`_ items: [Int]`).
    Omitted(Span),
}

/// Single function, method, or initializer parameter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Param {
    pub id: NodeId,
    pub ext_label: ParamLabel,
    pub int_name: Ident,
    pub ty: TypeExpr,
    pub default: Option<Expr>,
    pub is_variadic: bool,
    pub span: Span,
}

impl Param {
    /// Returns the required call-site external label, or `None` if omitted with `_`.
    pub fn external_label(&self) -> Option<&str> {
        match &self.ext_label {
            ParamLabel::SameAsName => Some(self.int_name.name.as_str()),
            ParamLabel::Explicit(ident) => Some(ident.name.as_str()),
            ParamLabel::Omitted(_) => None,
        }
    }
}

/// One source row in `@Test(arguments: [...])`. Its name is stable across
/// filtering and its argument expressions retain their original spans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestCase {
    pub name: String,
    pub arguments: Vec<Expr>,
    pub span: Span,
}

/// Function or method declaration (free function, inherent method, or trait requirement/default).
/// A property of a trait is the method that reads it, without parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuncDecl {
    pub id: NodeId,
    pub doc: Option<String>,
    pub is_test: bool,
    pub test_attr_span: Option<Span>,
    pub test_cases: Vec<TestCase>,
    pub vis: Visibility,
    pub is_static: bool,
    /// `var count: Int` in a trait or in one of its implementations.
    pub is_property: bool,
    pub name: Ident,
    pub generics: Vec<GenericParam>,
    pub params: Vec<Param>,
    pub ret_ty: Option<TypeExpr>,
    pub where_clause: Option<WhereClause>,
    /// `None` for bodyless trait requirements; `Some` for concrete functions/defaults.
    pub body: Option<Block>,
    pub span: Span,
}

/// Explicit initializer declaration inside `impl Type`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitDecl {
    pub id: NodeId,
    pub doc: Option<String>,
    pub vis: Visibility,
    pub params: Vec<Param>,
    pub where_clause: Option<WhereClause>,
    pub body: Block,
    pub span: Span,
}

/// Stored field declaration (`let`, `var`, or `weak var`) inside a struct or class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldDecl {
    pub id: NodeId,
    pub doc: Option<String>,
    pub vis: Visibility,
    pub is_weak: bool,
    pub is_var: bool,
    pub name: Ident,
    pub ty: TypeExpr,
    pub default: Option<Expr>,
    pub span: Span,
}

/// Read-only computed property (`var area: Int { self.width * self.height }`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputedPropDecl {
    pub id: NodeId,
    pub doc: Option<String>,
    pub vis: Visibility,
    pub name: Ident,
    pub ty: TypeExpr,
    pub body: Block,
    pub span: Span,
}

/// Value-type `struct` declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructDecl {
    pub id: NodeId,
    pub doc: Option<String>,
    pub vis: Visibility,
    pub name: Ident,
    pub generics: Vec<GenericParam>,
    pub synthesized_traits: Vec<Path>,
    pub where_clause: Option<WhereClause>,
    pub fields: Vec<FieldDecl>,
    pub computed_props: Vec<ComputedPropDecl>,
    pub span: Span,
}

/// Reference-counted identity declaration (`class` or `actor`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassDecl {
    pub id: NodeId,
    pub doc: Option<String>,
    pub vis: Visibility,
    /// Actors isolate their stored state behind a shareable handle.
    pub is_actor: bool,
    pub name: Ident,
    pub generics: Vec<GenericParam>,
    pub synthesized_traits: Vec<Path>,
    pub where_clause: Option<WhereClause>,
    pub fields: Vec<FieldDecl>,
    pub computed_props: Vec<ComputedPropDecl>,
    pub span: Span,
}

/// Single variant of an `enum` declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumCaseDecl {
    pub id: NodeId,
    pub doc: Option<String>,
    pub name: Ident,
    pub labels: Vec<Option<Ident>>,
    pub payload: Vec<TypeExpr>,
    /// `= value` after a payload type, one entry for each of them.
    pub defaults: Vec<Option<Expr>>,
    pub span: Span,
}

/// Algebraic `enum` declaration (including empty `enum Never {}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumDecl {
    pub id: NodeId,
    pub doc: Option<String>,
    pub vis: Visibility,
    pub name: Ident,
    pub generics: Vec<GenericParam>,
    pub synthesized_traits: Vec<Path>,
    pub where_clause: Option<WhereClause>,
    pub cases: Vec<EnumCaseDecl>,
    pub span: Span,
}

/// Associated type requirement inside a `trait` (`associatedtype Item` or `associatedtype Iter: Cursor`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssocTypeDecl {
    pub id: NodeId,
    pub doc: Option<String>,
    pub name: Ident,
    pub bounds: Vec<TraitBound>,
    pub span: Span,
}

/// Trait declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraitDecl {
    pub id: NodeId,
    pub doc: Option<String>,
    pub vis: Visibility,
    pub name: Ident,
    pub generics: Vec<GenericParam>,
    pub supertraits: Vec<TraitBound>,
    pub where_clause: Option<WhereClause>,
    pub assoc_types: Vec<AssocTypeDecl>,
    pub methods: Vec<FuncDecl>,
    pub span: Span,
}

/// Member inside an `impl` block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImplItem {
    Init(InitDecl),
    Method(FuncDecl),
    /// `static let`, a constant that is read through the type.
    Constant(ModuleLetDecl),
}

/// Inherent `impl<T> Type` or conformance `impl<T> Trait for Type` block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImplDecl {
    pub id: NodeId,
    pub doc: Option<String>,
    pub generics: Vec<GenericParam>,
    /// `None` for inherent `impl Type`, `Some` for `impl Trait for Type`.
    pub trait_ref: Option<TraitBound>,
    pub target_ty: TypeExpr,
    pub where_clause: Option<WhereClause>,
    pub items: Vec<ImplItem>,
    pub span: Span,
}

/// Type alias declaration `typealias Name<T> = TargetType`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeAliasDecl {
    pub id: NodeId,
    pub doc: Option<String>,
    pub vis: Visibility,
    pub name: Ident,
    pub generics: Vec<GenericParam>,
    pub target: TypeExpr,
    pub span: Span,
}

/// Module-level binding (`let` constant/atomic/service; `is_var` recorded so sema can reject module `var`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleLetDecl {
    pub id: NodeId,
    pub doc: Option<String>,
    pub vis: Visibility,
    pub is_var: bool,
    pub name: Ident,
    pub ty: Option<TypeExpr>,
    pub init: Expr,
    pub span: Span,
}
