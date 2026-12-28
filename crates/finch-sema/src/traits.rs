//! Trait coherence checking, built-in trait rules (`Cursor`, `Drop`, `Send`),
//! default & static trait method validation, conditional conformance overlap checking,
//! and existential (`any Trait`) object-safety (`guide/src/traits-and-generics.md`, `guide/src/traits-and-generics.md#coherence-one-field-wrappers-and-typealias`).

mod builtin;
mod coherence;
mod erased;
mod explain;
mod methods;
mod search;
mod send;

pub use builtin::{
    builtin_iterable_item, intrinsic_methods, is_iter_projection, item_projection, iter_projection,
    satisfies_builtin_trait,
};
pub(crate) use builtin::{intrinsic_method, iteration_types};
pub use coherence::check_traits_and_coherence;
pub use erased::{check_existential_object_safety, inherited_traits, needs_send};
pub(crate) use erased::{erased_bounds, erased_impl_bounds};
pub(crate) use methods::renamed;
pub use search::{
    TraitMethod, find_conformance, lookup_assoc_binding, lookup_trait_method_on_ty,
    match_applicable_conformance, match_conformance_head, satisfies_trait,
};
pub use send::{is_concrete_ty_send, is_ty_send};
