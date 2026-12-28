//! Change the typed body of a function before the checks that come after types.
//!
//! `finch mutate` puts other forms beside what a person wrote. A form has to
//! pass the same checks as written code, so it is there before definite
//! initialization, ownership, tasks and exit actions are checked. It is also
//! there before `x[k] = v` of a library type becomes calls, so that a change of
//! the right side reaches each copy of it with the same number.

use std::sync::Arc;

use finch_diagnostics::{DiagnosticBag, Span};
use finch_syntax::ast::Block;

use crate::hir::{BinaryOp, FuncKind, HirBlock, HirLocal, HirStmt};
use crate::ids::{DefId, LocalId};
use crate::module_loader::{self, ImportGraph, LoadedPackage, PackageInput};
use crate::ty::{BuiltinOwner, Ty};
use crate::{BuiltinProperty, SemaConfig, SemaOutput, analyze_changed, target_env_for};

/// Gets each body that a person wrote, once and in a fixed order. A body with an
/// error is left out.
pub trait RewriteBodies: Send + Sync {
    /// The files of all bodies that will follow.
    fn begin(&self, loaded: &LoadedPackage);

    fn rewrite(&self, body: Written<'_>, tools: &mut dyn Tools);
}

/// The rewriter that a check uses.
pub type Rewriter = Arc<dyn RewriteBodies>;

/// A function with a body in the source, and never one of a test.
pub struct Written<'a> {
    /// The module that has it, as an import names it.
    pub module: &'a str,
    pub kind: FuncKind,
    /// The trait that asks for this method.
    pub trait_def: Option<DefId>,
    /// The same body before its types were known. It tells what a person wrote:
    /// each expression there gives its span to the typed one.
    pub syntax: &'a Block,
    pub body: &'a mut HirBlock,
}

/// Something that a typed expression names, with what a list of declarations
/// needs to know of it.
pub struct Declared {
    /// Its full name: `fs.append(_:_:)`, `time.Duration.seconds(_:)`,
    /// `String.trimmed()`, `Array.first` or `bignum.RoundingMode.halfUp`.
    pub name: String,
    pub item: DeclaredItem,
    /// The names of the parameters inside of a function.
    pub parameters: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeclaredItem {
    Function(DefId),
    /// A property that the compiler supplies.
    Property(BuiltinOwner, BuiltinProperty),
    /// A case of an enum, by its tag.
    Case(DefId, u32),
}

/// What the type checker knows inside of the function.
pub trait Tools {
    /// A new variable that no source declares. Its name is for the dumps.
    fn temporary(&mut self, name: &str, ty: Ty, span: Span) -> LocalId;

    /// All variables of the function and its closures, in the order of their ids.
    fn locals(&self) -> &[HirLocal];

    /// Whether two values of the type `ty` have the operator, with a result of
    /// the same type. A comparison has a `Bool` for its result.
    fn has_operator(&self, op: BinaryOp, ty: &Ty) -> bool;

    /// `lhs op rhs` for an operator that the type has.
    fn operation(
        &self,
        op: BinaryOp,
        lhs: crate::HirExpr,
        rhs: crate::HirExpr,
        span: Span,
    ) -> crate::HirExpr;

    /// Give each closure in a second copy of a statement its own number.
    fn separate_closures(&mut self, copy: &mut HirStmt);

    /// The module and the name of a function, such as `log` and `info`. A
    /// function of the prelude has no module.
    fn declared_name(&self, def: DefId) -> Option<(&str, &str)>;

    /// Everything of the library in this program that has a name of its own. The
    /// order is that of the declarations.
    fn library(&self) -> Vec<Declared>;
}

/// [`crate::check_package_for`] with `rewriter` between the types and the other
/// checks.
pub fn check_package_changed(
    input: &PackageInput,
    config: SemaConfig,
    graph: ImportGraph,
    rewriter: Rewriter,
) -> SemaOutput {
    let mut bag = DiagnosticBag::new();
    let env = target_env_for(config.target);
    let loaded = module_loader::load_package_for(input, env, graph, &mut bag);
    rewriter.begin(&loaded);
    let package = analyze_changed(&loaded, Some(rewriter), &mut bag).into_typed_package();
    bag.sort_deterministic();
    SemaOutput {
        package,
        source_map: loaded.source_map,
        diagnostics: bag,
    }
}
