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
            ("func ", "(_ n: Bool) -> Bool { n }"),
            ("func own<", ">() {}"),
            ("struct Own<", "> { let own: Bool }"),
            ("struct Own {}\nimpl Own { func own<", ">() {} }"),
        ] {
            let source = format!("{before}{name}{after}\n");
            let found = errors(&source);
            assert_eq!(found.len(), 1, "{source}{found:#?}");
            let place = format!(
                "names.finch:{}:{}",
                before.lines().count(),
                before.lines().last().map_or(0, str::len) + 1
            );
            for part in ["E0209", &format!("`{name}` is a built-in type"), &place] {
                assert!(found[0].contains(part), "`{part}`:\n{}", found[0]);
            }
        }
    }
}

/// The file names the module by the last part of its path.
#[test]
fn an_imported_module_cannot_have_a_built_in_name() {
    let import = |module: &str| {
        let found = errors(&format!("import demo.{module}\n"));
        found.into_iter().filter(|e| e.contains("E0209")).count()
    };
    assert_eq!(import("Set"), 1);
    assert_eq!(import("Int"), 1);
    assert_eq!(import("sets"), 0);
}

/// A method and an associated type always stand after a dot.
#[test]
fn a_member_can_have_a_built_in_name() {
    let source = "trait Box { associatedtype Set; func Int() -> Self.Set }
struct One {}
impl Box for One { func Int() -> Bool { true } }
func test() -> Bool { One().Int() }
";
    assert_eq!(errors(source), [] as [&str; 0]);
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
