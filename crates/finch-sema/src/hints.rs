//! Finch spellings for names that people bring from other languages.
//!
//! Each hint only follows an error that already stands, so an entry can never
//! reject a program. `tests/familiar_names.rs` compiles every replacement.
//! Keep an entry only while that spelling is the one to use.

use finch_diagnostics::Diagnostic;

use crate::ids::WellKnown;
use crate::ty::Ty;

pub(crate) trait WithHint {
    fn with_hint(self, hint: Option<&str>) -> Self;
}

impl WithHint for Diagnostic {
    fn with_hint(self, hint: Option<&str>) -> Self {
        match hint {
            Some(hint) => self.with_help(hint),
            None => self,
        }
    }
}

/// A statement keyword or a type name in the place of a value.
pub(crate) fn value(name: &str) -> Option<&'static str> {
    Some(match name {
        "switch" => "use `match value { case .a => 1 case _ => 0 }`",
        "try" => "call the function and put `?` after it, as in `load()?`",
        "throw" | "raise" => "return the error, as in `return .err(problem)`",
        "await" | "async" => "call the function directly. Use `par let` to overlap calls",
        "null" | "None" | "undefined" => "use `nil`",
        "this" => "use `self`",
        "String" | "Int" | "Bool" | "Float64" | "UInt8" => {
            "this is a type. Call a method on a value, as in `\"ab\".repeating(2)`, or write `.some(value)` for an optional"
        }
        _ => return None,
    })
}

pub(crate) fn function(name: &str) -> Option<&'static str> {
    Some(match name {
        "Array" => {
            "write a literal such as `[1, 2]`. To repeat a value, use `(0..<count).stream().map { _ in value }.toArray()`"
        }
        "Dictionary" => "write a literal such as `[\"a\": 1]`, or `[:]` with a type annotation",
        "stride" => "use a `while` loop with a `var` counter",
        "Double" | "Float" => "use `Float64(value)`",
        "len" => "use `value.count`",
        "println" | "printf" | "puts" => "use `print(value)`",
        "fatalError" | "panic" => {
            "use `precondition(condition)` for a programmer mistake, or return a `Result`"
        }
        "Error" => "return `.err(value)` with an enum that names each failure",
        _ => return None,
    })
}

/// A known function called with arguments it does not take.
pub(crate) fn labels(name: &str, count: usize) -> Option<&'static str> {
    match (name, count) {
        ("precondition" | "assert", 2) => Some(
            "it takes only the condition and prints the source line. Put the reason in a comment, or return a `Result` with it",
        ),
        ("print", 2..) => Some("print one value, as in `print(f\"{a} {b}\")`"),
        _ => None,
    }
}

/// A plain function type does not promise that its captures are safe to share.
pub(crate) fn sharing(reason: &str) -> Option<&'static str> {
    reason
        .contains("unrestricted function type")
        .then_some("give the function type `& Send`, as in `let run: ((Input) -> Output) & Send`")
}

pub(crate) fn type_name(name: &str) -> Option<&'static str> {
    Some(match name {
        "Double" | "Float" | "float" => "use `Float64`",
        "string" | "str" | "Character" | "Substring" => "use `String`",
        "int" | "Integer" => "use `Int`",
        "bool" | "Boolean" => "use `Bool`",
        "Map" | "HashMap" => "use `[Key: Value]`",
        "Data" | "Bytes" => "use `[UInt8]`",
        "Any" | "AnyObject" => "use a generic parameter, or `any` with a trait",
        "Error" => "define an enum that names each failure, and use it in `Result<T, E>`",
        _ => return None,
    })
}

/// Collections and structs are values. Their methods return the new one.
pub(crate) fn method(receiver: &Ty, name: &str) -> Option<&'static str> {
    Some(match (receiver, name) {
        (Ty::Array(_), "append" | "push" | "add") => {
            "arrays are values. Write `items = items.appending(value)`"
        }
        (Ty::Array(_), "insert") => {
            "arrays are values. Write `items = items.inserting(value, at: index)`"
        }
        (Ty::Array(_), "remove") => "arrays are values. Write `items = items.removing(at: index)`",
        (Ty::Array(_), "removeLast" | "popLast" | "pop") => {
            "read `items.last`, then write `items = items.removingLast()`"
        }
        (Ty::Array(_), "removeFirst" | "shift") => {
            "read `items.first`, then write `items = items.removingFirst()`"
        }
        (Ty::Array(_), "sort") => "arrays are values. Write `items = items.sorted()`",
        (Ty::Array(_), "reverse") => "arrays are values. Write `items = items.reversed()`",
        (Ty::Array(_), "joined") => "use `items.join(\", \")`",
        (Ty::Dict(..), "removeValue" | "remove" | "delete") => {
            "dictionaries are values. Write `table = table.removing(key)`"
        }
        (Ty::Dict(..), "updateValue" | "insert" | "set") => "write `table[key] = value`",
        (Ty::Set(_), "insert" | "add") => {
            "sets are values. Write `members = members.inserting(value)`"
        }
        (Ty::Set(_), "remove" | "delete") => {
            "sets are values. Write `members = members.removing(value)`"
        }
        (Ty::String, "append" | "push") => "strings are values. Write `text += \"more\"`",
        (Ty::String, "startsWith" | "starts_with") => "use `text.hasPrefix(\"a\")`",
        (Ty::String, "endsWith" | "ends_with") => "use `text.hasSuffix(\"a\")`",
        (Ty::String, "trim" | "trimmingCharacters" | "strip") => "use `text.trimmed()`",
        (Ty::String, "upper" | "toUpperCase") => "use `text.uppercased()`",
        (Ty::String, "lower" | "toLowerCase") => "use `text.lowercased()`",
        (Ty::String, "replacingOccurrences" | "replace") => {
            "use `text.replacing(\"a\", with: \"b\")`"
        }
        _ => return None,
    })
}

pub(crate) fn property(receiver: &Ty, name: &str) -> Option<&'static str> {
    match (receiver, name) {
        (Ty::Array(_) | Ty::Dict(..) | Ty::Set(_), "length" | "size" | "len") => {
            Some("use `count`")
        }
        (Ty::String, "length" | "size" | "len") => {
            Some("use `text.count` for characters or `text.utf8.count` for bytes")
        }
        _ => None,
    }
}

pub(crate) const WRAP: &str = "Finch does not wrap values for you. Write `.some(value)`";

/// A plain number does not say its unit.
pub(crate) fn duration(expected: &Ty, found: &Ty) -> Option<&'static str> {
    let expected = match expected {
        Ty::Optional(inner) => inner,
        other => other,
    };
    (matches!(found, Ty::Int(_)) && expected.nominal_def() == Some(WellKnown::Duration.def_id()))
        .then_some("say the unit, for example `time.Duration.milliseconds(value)`")
}

/// `payload` is true when the value could fill the expected optional, and
/// `optional` when the found optional holds the expected type. In a `nested`
/// optional such as `Int??` the outer and the inner `nil` mean different things.
pub(crate) fn wrapping(payload: bool, optional: bool, nested: bool) -> Option<&'static str> {
    if payload && nested {
        Some(
            "this is an optional already. `.some(value)` says that there is an entry, even if `value` is `nil`. To pass on a missing entry, unwrap it and return `nil`",
        )
    } else if payload {
        Some(WRAP)
    } else if optional {
        Some("unwrap it with `guard let`, `if let` or a `??` fallback")
    } else {
        None
    }
}
