//! Compares the generated tables of the compiler with the functions as rustc
//! sees them, and links each name.
//!
//! The generator reads the source. If it takes an alias for another type, the
//! type of the function here differs from the row. The list has no signature,
//! only where each function is and how many arguments it has, so a function
//! that moved or has another arity does not compile. It comes from the same
//! generator, which fails for an export that it does not list.

#![cfg(all(feature = "batteries", not(miri)))]

#[macro_use]
mod shape;

use finch_abi::builtins::{self, Lowering};
use finch_abi::symbols::ALL_RUNTIME_SYMBOLS;
use shape::Shape;
use std::collections::BTreeMap;

struct Exported {
    name: &'static str,
    shape: Shape,
    linked: usize,
}

macro_rules! exported_functions {
    ($($name:expr, $arity:tt, $function:path;)+) => {
        fn exported_functions() -> Vec<Exported> {
            vec![$({
                // SAFETY: This declares the C export for address comparison only.
                // No symbol is invoked through a prototype supplied by the test.
                unsafe extern "C" {
                    #[link_name = $name]
                    fn linked();
                }
                Exported {
                    name: $name,
                    shape: shape!($arity; $function),
                    linked: linked as *const () as usize,
                }
            }),+]
        }
    };
}

include!("list.rs");

#[test]
fn every_row_has_the_type_of_its_function_and_links() {
    let mut rows = BTreeMap::new();
    for row in ALL_RUNTIME_SYMBOLS {
        let (params, results) = row.signature.expect(row.name);
        rows.insert(row.name, (params.to_vec(), results.to_vec()));
    }
    for row in builtins::ALL {
        if row.lowering == Lowering::Runtime {
            rows.insert(row.symbol, row.signature());
        }
    }
    for function in exported_functions() {
        let Exported {
            name,
            shape,
            linked,
        } = function;
        assert_eq!(shape.address, linked, "`{name}` links to another function");
        let row = rows.remove(name);
        assert_eq!(row, Some(shape.signature()), "the row of `{name}`");
    }
    assert!(rows.is_empty(), "rows without a function: {rows:?}");
}
