//! Declaration collection, built-in/prelude seeding, type expression resolution,
//! visibility checks, and struct memberwise `init`/`copy` synthesis (`guide/src/functions-and-closures.md`,
//! `guide/src/stdlib/prelude.md`, `guide/src/structs-and-classes.md`).

mod aliases;
mod blocks;
mod context;
mod functions;
mod impls;
mod memberwise;
mod model;
mod package;
mod properties;
mod seed;
mod test_files;
mod type_resolve;
mod types;
mod visibility;

pub(crate) use context::ConformanceIndex;
pub use context::{ModuleScope, SemaContext, TypeHead};
pub use model::{
    AssocTypeInfo, ComputedPropInfo, ConstantOwner, DefInfo, DefKind, EnumCaseInfo, EnumInfo,
    FieldInfo, FuncSig, FunctionBodies, ImplInfo, ModuleLetInfo, OpaqueInfo, ParamSig, RecordInfo,
    StoredKind, StoredPart, TraitInfo, TypeAliasInfo,
};
pub(crate) use model::{ConstantError, record_ty};
pub use package::collect_package;
pub(crate) use seed::{ELEMENT_PARAM, VALUE_PARAM};
pub use test_files::ModuleNames;
pub(crate) use type_resolve::*;
pub use type_resolve::{
    TypeLookup, instantiate_nominal, resolve_generic_params, resolve_trait_path,
    resolve_type_path_def,
};
pub(crate) use types::generic_args;
pub(crate) use visibility::check_ty_not_private;

use finch_syntax::ast;

use crate::hir::Vis;

/// Converts AST visibility to semantic [`Vis`].
pub fn to_vis(v: ast::Visibility) -> Vis {
    if v.is_pub() { Vis::Pub } else { Vis::Private }
}
