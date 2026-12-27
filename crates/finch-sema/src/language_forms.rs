//! The forms of the language that stand for a method of a library trait
//! (`guide/src/traits-and-generics.md#brackets-and-literals`).
//!
//! `x[key]`, `x[index]` and a literal have a fixed meaning for the native
//! collections. Any other type gets them from a trait that `stdlib/core` declares
//! in ordinary Finch. [`crate::operators`] does the same for the signs, whose
//! traits are part of the prelude. Only a declaration of the module
//! `collections` counts, never another trait with the same name.

use crate::collect::SemaContext;
use crate::ids::{CallableKey, DefId, ModuleId};

/// A trait of `collections` that the compiler looks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormTrait {
    /// `x[key]`
    Lookup,
    /// `x[key] = value`
    Keyed,
    /// `x[index]` and `x[index] = value`
    Indexed,
    /// `[a, b]`
    ListLiteral,
    /// `[a: b]`
    KeyedLiteral,
    /// Its values can stand where a native method takes an array.
    Container,
}

impl FormTrait {
    pub const ALL: [Self; 6] = [
        Self::Lookup,
        Self::Keyed,
        Self::Indexed,
        Self::ListLiteral,
        Self::KeyedLiteral,
        Self::Container,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Lookup => "Lookup",
            Self::Keyed => "Keyed",
            Self::Indexed => "Indexed",
            Self::ListLiteral => "ListLiteral",
            Self::KeyedLiteral => "KeyedLiteral",
            Self::Container => "Container",
        }
    }

    pub const fn is_literal(self) -> bool {
        matches!(self, Self::ListLiteral | Self::KeyedLiteral)
    }

    /// Whether an assignment replaces the value that has this trait. A class
    /// would change its object, or give the variable another one.
    pub const fn replaces_the_value(self) -> bool {
        matches!(self, Self::Keyed | Self::Indexed)
    }
}

/// What the compiler asks such a trait for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Form {
    ReadKey,
    ReadIndex,
    ChangeKey,
    ChangeIndex,
    List,
    Entries,
    /// All items as an array.
    Items,
}

impl Form {
    pub const fn of(self) -> FormTrait {
        match self {
            Self::ReadKey => FormTrait::Lookup,
            Self::ChangeKey => FormTrait::Keyed,
            Self::ReadIndex | Self::ChangeIndex => FormTrait::Indexed,
            Self::List => FormTrait::ListLiteral,
            Self::Entries => FormTrait::KeyedLiteral,
            Self::Items => FormTrait::Container,
        }
    }

    pub const fn is_static(self) -> bool {
        matches!(self, Self::List | Self::Entries)
    }

    pub const fn is_list(self) -> bool {
        matches!(self, Self::List)
    }

    pub fn method(self) -> CallableKey {
        let (name, labels): (_, &[Option<&str>]) = match self {
            Self::ReadKey => ("get", &[None]),
            Self::ReadIndex => ("item", &[Some("at")]),
            Self::ChangeKey => ("updating", &[None, None]),
            Self::ChangeIndex => ("updating", &[Some("at"), None]),
            Self::List => ("from", &[Some("items")]),
            Self::Entries => ("from", &[Some("entries")]),
            Self::Items => ("toArray", &[]),
        };
        let labels = labels.iter().map(|label| label.map(str::to_string));
        CallableKey::new(name, labels.collect())
    }
}

impl SemaContext {
    /// Remember a trait of the module `collections`, also when its own files
    /// are being tested.
    pub(crate) fn note_form_trait(&mut self, module: ModuleId, name: &str) {
        let of = FormTrait::ALL.into_iter().find(|of| of.name() == name);
        let def = self.modules.get(&module).and_then(|m| m.types.get(name));
        self.form_traits.extend(def.copied().zip(of));
    }

    /// The form that a trait gives to the types that have it.
    pub fn form_trait(&self, def: DefId) -> Option<FormTrait> {
        let mut known = self.form_traits.iter();
        known.find_map(|&(id, of)| (id == def).then_some(of))
    }
}
