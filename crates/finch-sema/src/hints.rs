//! Finch spellings for names that people bring from other languages.
//!
//! Each hint only follows an error that already stands, so an entry can never
//! reject a program. `tests/familiar_names.rs` compiles every replacement.
//! Keep an entry only while that spelling is the one to use.
//!
//! Below the tables are the errors that several checks report alike, such
//! as [`value_expected`] and [`private_method`], each built in one place.

use finch_diagnostics::{Diagnostic, Span, codes};
use finch_syntax::ast::{CallArg, ExprKind};

use crate::assoc::WhereEnv;
use crate::collect::{FuncSig, SemaContext};
use crate::ids::{DefId, ModuleId, PackageId, WellKnown};
use crate::traits::satisfies_trait;
use crate::ty::{BuiltinType, Ty};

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
        "Int" | "Float64" | "UInt8" => {
            "this is a type. To read a number from text, import `strings` and call `Int.parse(\"42\")`. For an optional write `.some(value)`"
        }
        "String" | "Bool" => {
            "this is a type. Call a method on a value, as in `\"ab\".repeating(2)`, or write `.some(value)` for an optional"
        }
        _ => return None,
    })
}

/// How to make a container with items. Its call takes no arguments.
pub(crate) const fn filled_container(container: BuiltinType) -> &'static str {
    match container {
        BuiltinType::Set => {
            "write a literal such as `#{1, 2}`, or `Set.from(items)` for the items of another collection"
        }
        BuiltinType::Dictionary => "write a literal such as `[\"a\": 1]`",
        _ => {
            "write a literal such as `[1, 2]`, or `items.toArray()` for the items of another collection. To repeat a value, use `(0..<count).stream().map { _ in value }.toArray()`"
        }
    }
}

pub(crate) fn function(name: &str) -> Option<&'static str> {
    Some(match name {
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

/// A way to walk an `Iterable` that it does not offer: `reversed()`, a
/// scope-free `iter()` or `view()`, or `cursor()` without its scope.
pub(crate) fn traversal_member(
    ctx: &SemaContext,
    env: &WhereEnv,
    receiver: &Ty,
    name: &str,
    labels: &[Option<String>],
    span: Span,
) -> Option<Diagnostic> {
    let has = |wk: WellKnown| satisfies_trait(ctx, receiver, wk.def_id(), env);
    if !labels.is_empty()
        || !matches!(name, "reversed" | "iter" | "view" | "cursor")
        || !has(WellKnown::Iterable)
    {
        return None;
    }
    let shown = ctx.display_ty(receiver);
    let (message, label, help) = match name {
        "reversed" => (
            format!("`{shown}` cannot start at the end"),
            "reversal needs an indexable source or a reversible view",
            "collect the items explicitly with `source.view().toArray().reversed()` or `stream.toArray().reversed()`",
        ),
        "cursor" => (
            format!("missing required argument `in:` in call to `cursor(in:)` on `{shown}`"),
            "only `for` supplies a traversal `Scope` implicitly",
            if has(WellKnown::Sequence) {
                "use `source.iter()` to open a cursor without a scope"
            } else {
                "pass the scope explicitly: `source.cursor(in: scope)`"
            },
        ),
        _ if has(WellKnown::Sequence) => return None,
        _ => (
            format!("`{shown}` needs a traversal scope and has no `{name}()` method"),
            "an Iterable may start producer tasks",
            "use a `for` loop, `source.withCursor { it in ... }` or require a `Sequence`",
        ),
    };
    Some(
        Diagnostic::error(message)
            .with_code(codes::E0236)
            .with_primary_label(span, label)
            .with_help(help),
    )
}

/// A known function, the only one of `candidates`, called with `count`
/// arguments that it does not take. A function of a program with the same
/// name is another function, and next to one the advice would mislead.
pub(crate) fn labels(
    ctx: &SemaContext,
    candidates: &[DefId],
    count: usize,
) -> Option<&'static str> {
    let &[id] = candidates else {
        return None;
    };
    match (WellKnown::from_def_id(id), count) {
        (Some(WellKnown::Precondition | WellKnown::Assert), 2) => Some(
            "it takes only the condition and prints the source line. Put the reason in a comment, or return a `Result` with it",
        ),
        (Some(WellKnown::Print), 2..) => Some("print one value, as in `print(f\"{a} {b}\")`"),
        // `strings.parseInt(utf8:in:)` is written in Finch and has no
        // identity here, so its library and its name stand for it.
        (None, 1 | 2) => {
            let sig = ctx.funcs.get(&id)?;
            let module = ctx.modules.get(&sig.module_id)?;
            (module.package_id == PackageId::STD && sig.name == "parseInt").then_some(
                "use `Int.parse(text)`, or `Int.parse(text, radix: 16)` for another base",
            )
        }
        _ => None,
    }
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

/// Functions of `strings` that take code units, and the encoding that
/// `strings.decode` has for the bytes of each.
const UNIT_DECODERS: [(&str, &str); 2] = [("decodeUtf16", "utf16"), ("decodeUtf32", "utf32")];

/// Tailored cold-path diagnostic when a call argument's type mismatches the
/// selected overload (e.g. a sibling 1-argument labeled overload accepts the
/// actual type, a raw `[UInt8]` array was passed to `decodeUtf16`/`decodeUtf32`,
/// or an array was passed to a 1-arg variadic overload with a labeled list sibling).
#[allow(clippy::too_many_arguments)]
#[cold]
pub(crate) fn argument_mismatch(
    ctx: &SemaContext,
    where_env: &WhereEnv,
    caller_module: ModuleId,
    sig: &FuncSig,
    self_ty: Option<&Ty>,
    param_index: usize,
    expected_elem: &Ty,
    actual_ty: &Ty,
    args: &[CallArg],
    arg_index: usize,
) -> Option<Diagnostic> {
    if actual_ty.is_error() {
        return None;
    }
    let arg = args.get(arg_index)?;

    // 1. General sibling 1-arg labeled overload hint: e.g. `row.append(aSpan)`
    // resolved to `append(_ text: String)`, while a visible sibling overload
    // `append(span: Span)` accepts `aSpan`'s actual type.
    if param_index == 0
        && args.len() == 1
        && arg.label.is_none()
        && sig
            .params
            .first()
            .is_some_and(|p| p.ext_label.is_none() && !p.is_variadic)
    {
        let siblings = if let Some(owner_def) = sig.owner_def {
            ctx.inherent_methods.get(&owner_def)
        } else {
            ctx.modules
                .get(&sig.module_id)
                .and_then(|m| m.funcs_by_base.get(&sig.name))
        };
        if let Some(label) = siblings.and_then(|ids| {
            ids.iter().find_map(|&id| {
                if id == sig.def_id {
                    return None;
                }
                let other = ctx.funcs.get(&id)?;
                if other.name != sig.name
                    || other.is_static != sig.is_static
                    || !ctx.can_see(other.vis, other.module_id, caller_module)
                {
                    return None;
                }
                let first = other.params.first()?;
                let label = first.ext_label.as_deref()?;
                let rest_defaulted = other.params[1..].iter().all(|p| p.has_default());
                if !rest_defaulted || first.is_variadic {
                    return None;
                }
                let candidate_ty =
                    where_env.normalize(ctx, &first.ty.substitute(&Default::default(), self_ty));
                where_env
                    .are_equal(ctx, &candidate_ty, actual_ty)
                    .then_some(label)
            })
        }) {
            let value = match &arg.value.kind {
                ExprKind::Ident(ident) => ident.name.as_str(),
                _ => "...",
            };
            let prefix = if sig.owner_def.is_none() && caller_module != sig.module_id {
                ctx.modules
                    .get(&sig.module_id)
                    .map_or_else(String::new, |m| format!("{}.", m.name))
            } else {
                String::new()
            };
            return Some(
                Diagnostic::error(format!(
                    "type mismatch in argument to `{}`: expected `{}`, found `{}`",
                    sig.name,
                    ctx.display_ty(expected_elem),
                    ctx.display_ty(actual_ty)
                ))
                .with_code(codes::E0371)
                .with_primary_label(arg.span, format!("missing `{label}:` label"))
                .with_help(format!("use `{prefix}{}({label}: {value})`", sig.name)),
            );
        }
    }

    // 2. Raw `[UInt8]` bytes passed to `strings.decodeUtf16` / `strings.decodeUtf32`.
    if sig.module_id == ModuleId::STD_STRINGS
        && *actual_ty == Ty::array(Ty::u8())
        && let Some((_, code)) = UNIT_DECODERS.iter().find(|(name, _)| *name == sig.name)
    {
        return Some(
            Diagnostic::error(format!(
                "expected `{}` code units, found `[UInt8]` bytes",
                ctx.display_ty(expected_elem)
            ))
            .with_code(codes::E0371)
            .with_primary_label(arg.span, "raw bytes need an explicit byte order")
            .with_help(format!(
                "use `strings.decode(bytes, as: .{code}(.little))` or choose `.big`"
            )),
        );
    }

    // 3. A positional variadic takes elements. When a labeled list form exists,
    // show the exact alternative.
    if sig.params.get(param_index).is_some_and(|p| p.is_variadic)
        && sig.params.len() == 1
        && args.len() == 1
        && let Ty::Array(inner) = actual_ty
        && where_env.are_equal(ctx, inner, expected_elem)
        && let Some(scope) = ctx.modules.get(&sig.module_id)
        && let Some(candidates) = scope.funcs_by_base.get(&sig.name)
        && let Some(label) = candidates.iter().find_map(|id| {
            let other = ctx.funcs.get(id)?;
            let [param] = other.params.as_slice() else {
                return None;
            };
            if !param.is_variadic
                && ctx.can_see(other.vis, other.module_id, caller_module)
                && where_env.are_equal(ctx, &param.ty, actual_ty)
            {
                param.ext_label.as_deref()
            } else {
                None
            }
        })
    {
        let prefix = if caller_module == sig.module_id {
            String::new()
        } else {
            format!("{}.", scope.name)
        };
        return Some(
            argument_mismatch_plain(
                ctx,
                expected_elem,
                actual_ty,
                arg.span,
                "each variadic argument must be a single element",
            )
            .with_help(format!(
                "pass the array with `{prefix}{}({label}: ...)`",
                sig.name
            )),
        );
    }

    None
}

/// An argument of the wrong type, with no more to say than the `label`.
pub(crate) fn argument_mismatch_plain(
    ctx: &SemaContext,
    expected: &Ty,
    actual: &Ty,
    span: Span,
    label: &str,
) -> Diagnostic {
    Diagnostic::error(format!(
        "type mismatch in argument: expected `{}`, found `{}`",
        ctx.display_ty(expected),
        ctx.display_ty(actual),
    ))
    .with_code(codes::E0371)
    .with_primary_label(span, label)
}

/// A type of another module that only the standard library may construct or
/// call.
#[cold]
pub(crate) fn private_stdlib_type(name: &str, span: Span) -> Diagnostic {
    Diagnostic::error(format!("type `{name}` is internal to the standard library"))
        .with_code(codes::E0216)
        .with_primary_label(span, "private to the standard library")
}

/// A method that its module keeps to itself, called or taken as a value.
/// `owner` is the type as the message shows it.
pub(crate) fn private_method(sig: &FuncSig, owner: &str, span: Span) -> Diagnostic {
    Diagnostic::error(format!(
        "method `{}` on `{owner}` is private",
        sig.callable_key
    ))
    .with_code(codes::E0234)
    .with_primary_label(span, "private method")
}

/// Type arguments that neither the call nor its context fixes. `what` names
/// them and their owner, as in "type argument `T` for `Box`".
pub(crate) fn cannot_infer(what: &str, span: Span, label: &str) -> Diagnostic {
    Diagnostic::error(format!("cannot infer {what}"))
        .with_code(codes::E0367)
        .with_primary_label(span, label)
}

/// A direct call of `Drop.drop`, which only the final release makes.
pub(crate) fn runtime_only_drop(span: Span) -> Diagnostic {
    Diagnostic::error("`Drop.drop()` can only be invoked by the runtime on final release")
        .with_code(codes::E0276)
        .with_primary_label(span, "direct calls to `drop()` are forbidden")
}

/// A type where an expression needs a value.
pub(crate) fn value_expected(span: Span) -> Diagnostic {
    Diagnostic::error("expected a value, found a type")
        .with_code(codes::E0359)
        .with_primary_label(span, "call a constructor or select a member")
}

/// `.case` on a type `shown` that has no case of that name.
pub(crate) fn no_such_case(shown: &str, case: &str, span: Span) -> Diagnostic {
    Diagnostic::error(format!("type `{shown}` has no case `.{case}`"))
        .with_code(codes::E0352)
        .with_primary_label(span, "unknown enum case")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg_attr(miri, ignore = "loading a package looks its paths up on disk")]
    fn every_unit_decoder_is_a_public_function_of_strings() {
        crate::toolchain_names::assert_public(
            ModuleId::STD_STRINGS,
            &UNIT_DECODERS.map(|(name, _)| name),
        );
    }
}
