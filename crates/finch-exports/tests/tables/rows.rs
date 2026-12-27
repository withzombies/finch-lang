//! Turns each exported function into a row of a table.

use crate::source::{Argument, Export, Fact, Source};
use std::fmt::Write;
use syn::Type;

const EFFECTS: [&str; 7] = [
    "Pure", "Allocate", "Blocking", "Release", "Wait", "Suspend", "Cleanup",
];

/// The files below `crates/` and their contents.
pub fn files(source: &Source, command: &str) -> Result<Vec<(&'static str, String)>, String> {
    let mut symbols = String::new();
    let mut builtins = String::new();
    let mut functions = String::new();
    for (name, export) in &source.exports {
        let arity = match &export.facts {
            Some((word, facts)) if word == "builtin" => {
                let (row, arity) = builtin(export, facts)?;
                writeln!(builtins, "            {row}").map_err(|e| e.to_string())?;
                arity
            }
            facts => {
                let facts = facts.as_ref().map(|(_, facts)| &facts[..]);
                let (row, arity) = symbol(source, export, facts.unwrap_or_default())?;
                writeln!(symbols, "    {row}").map_err(|e| e.to_string())?;
                arity
            }
        };
        let linked = match export.linked_as {
            Some(name) => format!("finch_abi::{name}"),
            None => format!("\"{name}\""),
        };
        let path = &export.path;
        writeln!(functions, "    {linked}, {arity}, {path};").map_err(|e| e.to_string())?;
    }
    let head = format!(
        "// Generated from the exported functions of finch-rt. Do not edit it. Run\n// {command}\n\n"
    );
    Ok(vec![
        (
            "finch-abi/src/symbols/exported.rs",
            format!(
                "{head}use super::*;\n\nruntime_symbols! {{\n    \
                 /// The functions that every runtime archive has to export.\n    \
                 ALL_RUNTIME_SYMBOLS, exported;\n\n{symbols}}}\n"
            ),
        ),
        (
            "finch-abi/src/builtins/exported.rs",
            format!(
                "{head}/// Passes the rows of the exported functions on, after those that are given.\n\
                 macro_rules! with_exported {{\n    ($registry:ident! {{ $($others:tt)* }}) => {{\n        \
                 $registry! {{\n            $($others)*\n{builtins}        }}\n    }};\n}}\n"
            ),
        ),
        (
            "finch-rt/tests/exported_functions/list.rs",
            format!("{head}exported_functions! {{\n{functions}}}\n"),
        ),
    ])
}

/// The arguments and the result as C sees them, in the words of `symbols.rs`.
type Signature = (Vec<String>, Option<String>);

fn c_signature(source: &Source, export: &Export) -> Result<Signature, String> {
    let fail = |what: String| export.error(what);
    let mut params = Vec::new();
    for (name, argument) in &export.arguments {
        let scalar = match argument {
            Argument::Type(ty) => source.scalar(ty),
            Argument::Kind(kind) => c_kind(&kind.to_string()).map(String::from),
        };
        params.push(scalar.map_err(|e| fail(format!("argument `{name}`: {e}")))?);
    }
    for (name, ty) in export.slots.iter().flatten() {
        let slot = source.address(ty);
        params.push(slot.map_err(|e| fail(format!("slot `{name}`: {e}")))?);
    }
    let result = export.result.as_ref().map(|ty| source.scalar(ty));
    let result = result.transpose();
    Ok((params, result.map_err(|e| fail(format!("result: {e}")))?))
}

/// Compare every declaration of a runtime function in `caller` with the
/// function.
pub fn check_imports(runtime: &Source, caller: &Source) -> Result<(), String> {
    for import in &caller.imports {
        let export = runtime.exports.get(&import.name);
        let export = export.ok_or_else(|| import.error("the runtime does not export it"))?;
        let (declared, defined) = (c_signature(caller, import)?, c_signature(runtime, export)?);
        if declared != defined {
            let what = format!("declared as {declared:?}, but the runtime has {defined:?}");
            return Err(import.error(what));
        }
    }
    Ok(())
}

/// A row of `finch_abi::symbols` and how many arguments C passes.
fn symbol(source: &Source, export: &Export, facts: &[Fact]) -> Result<(String, usize), String> {
    let fail = |what: String| export.error(what);
    let (params, result) = c_signature(source, export)?;

    let mut row = format!("RT_{}(", export.name["rt_".len()..].to_uppercase());
    row += &params.join(", ");
    row.push(')');
    if let Some(result) = &result {
        row = format!("{row} -> {result}");
    }
    row = match export.linked_as {
        Some(name) => format!("{row} = crate::{name}"),
        None => format!("{row} = \"{}\"", export.name),
    };
    let mut seen = Vec::new();
    for fact in facts {
        let Fact::Word(word, values) = fact else {
            return Err(fail("only `builtin` names modules".into()));
        };
        if seen.contains(&word) {
            return Err(fail(format!("`{word}` twice")));
        }
        seen.push(word);
        let values: Vec<_> = values.iter().map(String::as_str).collect();
        match (word.as_str(), &values[..]) {
            ("parks" | "refuses" | "names_caller", []) => row = format!("{row}, {word}"),
            ("takes", [index]) => {
                if !index.parse().is_ok_and(|index: usize| index < params.len()) {
                    return Err(fail(format!("there is no argument {index}")));
                }
                row = format!("{row}, takes({index})");
            }
            ("fails", [case]) => {
                let slot = params.last().is_some_and(|last| last.starts_with("Slot("));
                if result.as_deref() != Some("I32") || !slot {
                    let what = "a checked call returns an i32 and ends with the message";
                    return Err(fail(what.into()));
                }
                row = format!("{row}, fails({case})");
            }
            _ => return Err(fail(format!("unknown fact `{word}`"))),
        }
    }
    Ok((row + ";", params.len()))
}

/// The C type of an argument of `buffer_export!`.
fn c_kind(kind: &str) -> Result<&'static str, String> {
    match kind {
        "i64" | "u64" => Ok("I64"),
        "u8" | "flag" | "present" => Ok("I8"),
        "f64" => Ok("F64"),
        "udp" => Ok("Object"),
        _ => finch_kind(kind).map(|_| "Object"),
    }
}

/// The Finch type of an argument of `buffer_export!`.
fn finch_kind(kind: &str) -> Result<&'static str, String> {
    match kind {
        "i64" => Ok("Int"),
        "u64" => Ok("UInt"),
        "f64" => Ok("Float64"),
        "flag" => Ok("Bool"),
        "text" | "text_bytes" | "raw_text" => Ok("Text"),
        "bytes" | "bytes_text" | "raw_bytes" => Ok("Bytes"),
        "units16" => Ok("Utf16Units"),
        "units32" => Ok("Utf32Units"),
        "scalars" => Ok("Scalars"),
        _ => Err(format!("unknown kind `{kind}`")),
    }
}

/// The Finch type that a type in a signature stands for. A pointer or a byte
/// alone does not say which one it is.
fn finch_type(ty: &Type, argument: bool) -> Result<&'static str, String> {
    let name = match ty {
        Type::Path(path) => path.path.get_ident().map(ToString::to_string),
        _ => None,
    };
    match name.as_deref() {
        Some("i64") => Ok("Int"),
        Some("u64") => Ok("UInt"),
        Some("f64") => Ok("Float64"),
        Some("Flag") => Ok("Bool"),
        Some("ExclusiveBytes") if argument => Ok("ExclusiveBytes"),
        Some("NewText") if !argument => Ok("Text"),
        Some("NewBytes") if !argument => Ok("Bytes"),
        Some("NewUtf16Units") if !argument => Ok("Utf16Units"),
        _ => Err("name the type that it has in Finch, see batteries/input.rs".into()),
    }
}

/// A row of `finch_abi::builtins` and how many arguments C passes.
fn builtin(export: &Export, facts: &[Fact]) -> Result<(String, usize), String> {
    let fail = |what: String| export.error(what);
    let mut modules = Vec::new();
    let mut effects = Vec::new();
    let mut labels = Vec::new();
    let mut names_caller = "";
    for fact in facts {
        match fact {
            Fact::Module(name) => modules.push(format!("{name:?}")),
            Fact::Word(word, values) if word == "labels" => labels.extend(values.clone()),
            Fact::Word(word, _) if word == "names_caller" => names_caller = " + names_caller",
            Fact::Word(word, _) if EFFECTS.contains(&word.as_str()) => effects.push(word),
            Fact::Word(word, _) => return Err(fail(format!("unknown fact `{word}`"))),
        }
    }
    let [effect] = effects[..] else {
        return Err(fail(format!("name one effect of {EFFECTS:?}")));
    };
    if modules.is_empty() {
        return Err(fail("name the modules that may import it".into()));
    }

    let mut params = Vec::new();
    let mut optional = false;
    for (name, argument) in &export.arguments {
        let ty = match argument {
            Argument::Kind(kind) if kind == "present" && !optional => {
                optional = true;
                continue;
            }
            Argument::Kind(kind) => finch_kind(&kind.to_string()),
            Argument::Type(ty) => finch_type(ty, true),
        };
        let ty = ty.map_err(|e| fail(format!("argument `{name}`: {e}")))?;
        let mut param = ty.to_owned();
        if std::mem::take(&mut optional) {
            param = format!("Optional(&{ty})");
        }
        if let Some(index) = labels.iter().position(|label| label == name) {
            param = format!("{param} as {}", labels.swap_remove(index));
        }
        params.push(param);
    }
    if optional {
        return Err(fail("nothing follows `present`".into()));
    }
    if let Some(label) = labels.first() {
        return Err(fail(format!("there is no argument `{label}`")));
    }

    let result = finch_result(export).map_err(fail)?;
    let slots: usize = export.slots.iter().map(Vec::len).sum();
    let (name, modules, params) = (&export.name, modules.join(", "), params.join(", "));
    let row = format!("{name} [{modules}] ({params}) -> {result}, {effect}{names_caller};");
    Ok((row, export.arguments.len() + slots))
}

fn finch_result(export: &Export) -> Result<String, String> {
    let returned = export.result.as_ref();
    let Some(first) = export.slots.first() else {
        let ty = returned.ok_or("a builtin needs a result")?;
        return Ok(finch_type(ty, false)
            .map_err(|e| format!("result: {e}"))?
            .into());
    };
    let is = |ty: &Type, name: &str| matches!(ty, Type::Path(p) if p.path.is_ident(name));
    // The first slot can say whether the others hold a value.
    let optional = first.first().is_some_and(|(_, ty)| is(ty, "Present"));
    let mut groups = Vec::new();
    for (index, group) in export.slots.iter().enumerate() {
        let skipped = usize::from(optional && index == 0);
        let mut types = Vec::new();
        for (name, ty) in group.iter().skip(skipped) {
            types.push(finch_type(ty, false).map_err(|e| format!("slot `{name}`: {e}"))?);
        }
        groups.push(match &types[..] {
            [] => return Err("nothing follows `Present`".into()),
            [one] => (*one).to_owned(),
            _ => format!("Tuple(&[{}])", types.join(", ")),
        });
    }
    let mut value = match &groups[..] {
        [one] => one.clone(),
        _ => format!("Tuple(&[{}])", groups.join(", ")),
    };
    if optional {
        value = format!("Optional(&{value})");
    }
    match returned {
        None if value.starts_with("Tuple") => Ok(value),
        Some(ty) if is(ty, "Present") => Ok(format!("Optional(&{value})")),
        Some(ty) if is(ty, "Failed") => Ok(format!("Fallible(&{value})")),
        _ => {
            Err("with output slots it returns `Present` or `Failed`, or nothing for a tuple".into())
        }
    }
}
