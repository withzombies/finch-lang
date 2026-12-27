//! A declaration cannot have the name of a built-in type.

use finch_diagnostics::render_plain;
use finch_sema::check_source;

const NAMES: [&str; 18] = [
    "Void",
    "Never",
    "Bool",
    "Float64",
    "String",
    "Array",
    "Set",
    "Optional",
    "Dictionary",
    "Map",
    "Result",
    "Int",
    "Int8",
    "Int16",
    "Int32",
    "UInt",
    "UInt8",
    "UInt64",
];

fn errors(source: &str) -> Vec<String> {
    let checked = check_source("names.finch", source.to_string());
    let found = checked.diagnostics.diagnostics().iter();
    found
        .map(|error| render_plain(&checked.source_map, error))
        .collect()
}

#[test]
fn every_built_in_name_is_taken_for_every_kind() {
    for name in NAMES {
        for (before, after) in [
            ("struct ", " { let own: Bool }"),
            ("class ", " { let own: Bool = true }"),
            ("actor ", " { var own: Bool = true }"),
            ("enum ", " { case own }"),
            ("trait ", " { func own() -> Bool }"),
            ("pub typealias ", " = (Bool, Bool)"),
        ] {
            let source = format!("{before}{name}{after}\n");
            let found = errors(&source);
            assert_eq!(found.len(), 1, "{source}{found:#?}");
            let place = format!("names.finch:1:{}", before.len() + 1);
            for part in ["E0209", &format!("`{name}` is a built-in type"), &place] {
                assert!(found[0].contains(part), "`{part}`:\n{}", found[0]);
            }
        }
    }
}

/// These come from the standard library, and ordinary lookup finds an own
/// declaration first.
#[test]
fn a_name_of_the_library_is_free() {
    for name in ["Range", "Stream", "Duration", "Ordering", "Sets", "Float"] {
        let source = format!(
            "struct {name} {{ let own: Int }}\nfunc test(_ x: {name}) -> Int {{ x.own + {name}(own: 1).own }}\n"
        );
        assert_eq!(errors(&source), [] as [&str; 0], "{source}");
    }
}
