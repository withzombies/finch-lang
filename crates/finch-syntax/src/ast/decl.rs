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

    /// The name, visibility and generic parameters of a type declaration.
    pub fn type_header(&self) -> Option<(&Ident, Visibility, &[GenericParam])> {
        match self {
            Self::Struct(d) => Some((&d.name, d.vis, &d.generics)),
            Self::Class(d) => Some((&d.name, d.vis, &d.generics)),
            Self::Enum(d) => Some((&d.name, d.vis, &d.generics)),
            Self::Trait(d) => Some((&d.name, d.vis, &d.generics)),
            Self::TypeAlias(d) => Some((&d.name, d.vis, &d.generics)),
            Self::Import(_) | Self::Func(_) | Self::Impl(_) | Self::ModuleLet(_) | Self::Error => {
                None
            }
        }
    }
}

/// What a [`NamedItem`] is. The first seven are declarations of a module and
/// the others are members of one.
#[derive(Debug, Clone, Copy)]
pub enum NamedItemKind<'a> {
    Func(&'a FuncDecl),
    Struct(&'a StructDecl),
    Class(&'a ClassDecl),
    Enum(&'a EnumDecl),
    Trait(&'a TraitDecl),
    TypeAlias(&'a TypeAliasDecl),
    ModuleLet(&'a ModuleLetDecl),
    Field(&'a FieldDecl),
    ComputedProp(&'a ComputedPropDecl),
    Case(&'a EnumCaseDecl),
    AssocType(&'a AssocTypeDecl),
    TraitMethod(&'a FuncDecl),
    Method(&'a FuncDecl),
    Init(&'a InitDecl),
    Constant(&'a ModuleLetDecl),
}

/// Where a [`NamedItem`] is declared.
#[derive(Debug, Clone, Copy)]
pub enum ItemParent<'a> {
    /// The item is the declaration itself.
    Module,
    /// A member of the struct, class, enum or trait with this name.
    Type(&'a Ident),
    /// A member of an `impl` block, which has no name of its own.
    Impl(&'a ImplDecl),
}

/// A declaration or one of its members, as [`Decl::named_items`] lists them.
#[derive(Debug, Clone, Copy)]
pub struct NamedItem<'a> {
    pub kind: NamedItemKind<'a>,
    /// `None` for an initializer.
    pub name: Option<&'a Ident>,
    /// The item's own span. The parser gives a declaration the span of the
    /// item it holds, so for the first item this is [`Decl::span`].
    pub span: Span,
    pub doc: Option<&'a String>,
    /// The position among the members of the same kind: the index of a field,
    /// the tag of a case, the position of an item in its `impl` block.
    pub index: usize,
    pub parent: ItemParent<'a>,
}

impl NamedItem<'_> {
    /// The span of the name, or of the whole item when it has none.
    pub fn name_span(&self) -> Span {
        self.name.map_or(self.span, |name| name.span)
    }

    /// Whether the item is declared inside a type or an `impl` block.
    pub const fn is_member(&self) -> bool {
        !matches!(self.parent, ItemParent::Module)
    }
}

impl Decl {
    /// The declaration, if it has a name, followed by its members: fields,
    /// computed properties, cases, associated types, trait methods and the
    /// items of an `impl` block. A new kind of member is listed here once
    /// for every tool that walks declarations.
    pub fn named_items(&self) -> Vec<NamedItem<'_>> {
        use NamedItemKind as K;
        let top = ItemParent::Module;
        let own = match &self.kind {
            DeclKind::Func(d) => Some(item(top, 0, K::Func(d), Some(&d.name), d.span, &d.doc)),
            DeclKind::Struct(d) => Some(item(top, 0, K::Struct(d), Some(&d.name), d.span, &d.doc)),
            DeclKind::Class(d) => Some(item(top, 0, K::Class(d), Some(&d.name), d.span, &d.doc)),
            DeclKind::Enum(d) => Some(item(top, 0, K::Enum(d), Some(&d.name), d.span, &d.doc)),
            DeclKind::Trait(d) => Some(item(top, 0, K::Trait(d), Some(&d.name), d.span, &d.doc)),
            DeclKind::TypeAlias(d) => {
                Some(item(top, 0, K::TypeAlias(d), Some(&d.name), d.span, &d.doc))
            }
            DeclKind::ModuleLet(d) => {
                Some(item(top, 0, K::ModuleLet(d), Some(&d.name), d.span, &d.doc))
            }
            DeclKind::Impl(_) | DeclKind::Import(_) | DeclKind::Error => None,
        };
        let mut items: Vec<NamedItem<'_>> = own.into_iter().collect();
        match &self.kind {
            DeclKind::Struct(StructDecl {
                name,
                fields,
                computed_props,
                ..
            })
            | DeclKind::Class(ClassDecl {
                name,
                fields,
                computed_props,
                ..
            }) => {
                let owner = ItemParent::Type(name);
                items.extend(
                    fields
                        .iter()
                        .enumerate()
                        .map(|(i, f)| item(owner, i, K::Field(f), Some(&f.name), f.span, &f.doc)),
                );
                items.extend(computed_props.iter().enumerate().map(|(i, p)| {
                    item(owner, i, K::ComputedProp(p), Some(&p.name), p.span, &p.doc)
                }));
            }
            DeclKind::Enum(d) => {
                let owner = ItemParent::Type(&d.name);
                items.extend(
                    d.cases
                        .iter()
                        .enumerate()
                        .map(|(i, c)| item(owner, i, K::Case(c), Some(&c.name), c.span, &c.doc)),
                );
            }
            DeclKind::Trait(d) => {
                let owner = ItemParent::Type(&d.name);
                items.extend(
                    d.assoc_types.iter().enumerate().map(|(i, a)| {
                        item(owner, i, K::AssocType(a), Some(&a.name), a.span, &a.doc)
                    }),
                );
                items.extend(d.methods.iter().enumerate().map(|(i, m)| {
                    item(owner, i, K::TraitMethod(m), Some(&m.name), m.span, &m.doc)
                }));
            }
            DeclKind::Impl(d) => {
                let owner = ItemParent::Impl(d);
                items.extend(d.items.iter().enumerate().map(|(i, member)| match member {
                    ImplItem::Init(init) => {
                        item(owner, i, K::Init(init), None, init.span, &init.doc)
                    }
                    ImplItem::Method(m) => {
                        item(owner, i, K::Method(m), Some(&m.name), m.span, &m.doc)
                    }
                    ImplItem::Constant(c) => {
                        item(owner, i, K::Constant(c), Some(&c.name), c.span, &c.doc)
                    }
                }));
            }
            DeclKind::Func(_)
            | DeclKind::TypeAlias(_)
            | DeclKind::ModuleLet(_)
            | DeclKind::Import(_)
            | DeclKind::Error => {}
        }
        items
    }
}

fn item<'a>(
    parent: ItemParent<'a>,
    index: usize,
    kind: NamedItemKind<'a>,
    name: Option<&'a Ident>,
    span: Span,
    doc: &'a Option<String>,
) -> NamedItem<'a> {
    NamedItem {
        kind,
        name,
        span,
        doc: doc.as_ref(),
        index,
        parent,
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

/// What `@Test(...)` tells the runner about each case of a test.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TestOptions {
    /// It measures real time, so nothing else may run beside it.
    pub alone: bool,
    /// What it shares with others. Cases with the same name never overlap.
    pub sharing: Option<String>,
    pub limit_ms: u64,
    /// How many tries a test that draws values makes. The parser leaves `None`
    /// for the usual number, and so does a test that draws none.
    pub tries: Option<u64>,
}

/// The tries of a test with a `testing.Draw`, unless it names another number.
pub const USUAL_TRIES: u64 = 1000;

impl Default for TestOptions {
    fn default() -> Self {
        Self {
            alone: false,
            sharing: None,
            limit_ms: 60_000,
            tries: None,
        }
    }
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
    pub test_options: TestOptions,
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
