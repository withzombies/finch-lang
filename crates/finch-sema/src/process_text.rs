//! W0001 warns at a command-text sink, after name and label resolution.
//! The same spelling on an unrelated type or the explicit argv overload
//! must remain an ordinary string operation.

use finch_diagnostics::{Diagnostic, DiagnosticBag, codes};
use finch_syntax::ast::{BinaryOp, CallArg, Expr, ExprKind, StringPart};

use crate::collect::FuncSig;
use crate::ids::ModuleId;

/// Their first argument is the source of a shell script.
const SHELL_SINKS: [&str; 3] = ["shell", "shellChecked", "shellWith"];
/// Their first argument is split into a program and its arguments.
const LINE_SINKS: [&str; 5] = ["parse", "runLine", "run", "runText", "runChecked"];
/// The label of the overloads that take a program and a list instead.
const ARGV_LABEL: &str = "args";

pub(crate) fn check_interpolation(
    sig: &FuncSig,
    args: &[CallArg],
    mapping: &[usize],
    bag: &mut DiagnosticBag,
) {
    if sig.module_id != ModuleId::STD_PROCESS {
        return;
    }
    let name = sig.name.as_str();
    let shell = SHELL_SINKS.contains(&name);
    if !shell && !LINE_SINKS.contains(&name) {
        return;
    }
    // A literal argv overload has a program parameter instead of line.
    if !shell
        && sig
            .params
            .iter()
            .any(|p| p.ext_label.as_deref() == Some(ARGV_LABEL))
    {
        return;
    }
    if let Some((arg, _)) = args.iter().zip(mapping).find(|(_, i)| **i == 0) {
        inspect(&arg.value, shell, bag);
    }
}

// Keep the warning local to expressions with data-dependent values. In
// particular a negative number is a unary expression in the syntax tree.
fn fixed(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::StringLit(_)
        | ExprKind::IntLit { .. }
        | ExprKind::FloatLit { .. }
        | ExprKind::BoolLit(_) => true,
        ExprKind::Grouped(inner) | ExprKind::Unary { operand: inner, .. } => fixed(inner),
        ExprKind::Binary { lhs, rhs, .. } => fixed(lhs) && fixed(rhs),
        ExprKind::InterpolatedString(parts) => parts.iter().all(|part| match part {
            StringPart::Literal(_) => true,
            StringPart::Formatted(field) => fixed(&field.value),
        }),
        _ => false,
    }
}

fn inspect(expr: &Expr, shell: bool, bag: &mut DiagnosticBag) {
    match &expr.kind {
        ExprKind::Grouped(inner) => inspect(inner, shell, bag),
        ExprKind::Block(block) => {
            if let Some(value) = block.single_expr() {
                inspect(value, shell, bag);
            }
        }
        ExprKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            if let Some(value) = then_branch.single_expr() {
                inspect(value, shell, bag);
            }
            if let Some(value) = else_branch {
                inspect(value, shell, bag);
            }
        }
        ExprKind::Match { arms, .. } => {
            for arm in arms {
                inspect(&arm.body, shell, bag);
            }
        }
        ExprKind::Binary {
            op: BinaryOp::Add,
            lhs,
            rhs,
        } => {
            inspect(lhs, shell, bag);
            inspect(rhs, shell, bag);
        }
        ExprKind::InterpolatedString(parts) => {
            for part in parts {
                let value = match part {
                    StringPart::Literal(_) => continue,
                    StringPart::Formatted(field) => &field.value,
                };
                if fixed(value) {
                    continue;
                }
                let (risk, help) = if shell {
                    (
                        "interpolation becomes shell source",
                        r#"keep the script fixed and pass data with `process.shell(script, args: [value])`, using `"$1"` inside the script"#,
                    )
                } else {
                    (
                        "interpolation can change the command's arguments",
                        "parse fixed text and use `.arg(value)`, or pass a literal argument list with `args:`",
                    )
                };
                bag.emit(
                    Diagnostic::warning(risk)
                        .with_code(codes::W0001)
                        .with_primary_label(
                            value.span,
                            "this expression is inserted before parsing",
                        )
                        .with_help(help),
                );
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg_attr(miri, ignore = "loading a package looks its paths up on disk")]
    fn every_command_sink_is_a_public_function_of_process() {
        let mut names = SHELL_SINKS.to_vec();
        names.extend(LINE_SINKS);
        let ctx = crate::toolchain_names::assert_public(ModuleId::STD_PROCESS, &names);
        for name in ["run", "runText", "runChecked"] {
            let mut forms = ctx.funcs.values().filter(|sig| {
                sig.module_id == ModuleId::STD_PROCESS && sig.owner_ty.is_none() && sig.name == name
            });
            assert!(
                forms.any(|sig| {
                    let mut labels = sig.params.iter().map(|p| p.ext_label.as_deref());
                    labels.any(|label| label == Some(ARGV_LABEL))
                }),
                "`{name}` has no form with `{ARGV_LABEL}:`"
            );
        }
    }
}
