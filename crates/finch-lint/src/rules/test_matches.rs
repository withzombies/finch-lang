//! A `match` on a `Result` or an optional whose other arm only fails the test
//! is `let x = #require(e)`, followed by what the good arm does.
//!
//! The names of that arm then belong to the block around the match, and their
//! values live until its end. The edit is offered only if neither changes what
//! the code after the match does.

use std::collections::BTreeSet;

use finch_diagnostics::{BytePos, DiagnosticBag, Span};
use finch_sema::hir::{HirAssignTarget, HirCondition, HirMatchArm, HirPatLiteral};
use finch_sema::updates::Declarations;
use finch_sema::visit::{self, Visitor};
use finch_sema::{
    DefId, HirBlock, HirExpr, HirExprKind as Expr, HirPattern, HirPatternKind as Pattern, HirStmt,
    HirStmtKind as Stmt, LocalId, Ty, WellKnown,
};
use finch_syntax::lexer::is_ident_continue;

use super::LintContext;
use super::collection_copies::Program;
use super::test_guards::{always_matches, is_failure, only_fails};
use crate::LintCode;

pub(crate) fn check(block: &HirBlock, program: &Program<'_>, ctx: &mut LintContext<'_>) {
    for (index, statement) in block.stmts.iter().enumerate() {
        if let Stmt::Expr(found) = &statement.kind {
            let after = After {
                statements: &block.stmts[index + 1..],
                tail: block.tail_expr.as_deref(),
            };
            check_match(found, &after, program, ctx);
        }
    }
    if let Some(tail) = &block.tail_expr {
        check_match(tail, &After::default(), program, ctx);
    }
}

/// What follows the match in its block.
#[derive(Default)]
struct After<'a> {
    statements: &'a [HirStmt],
    tail: Option<&'a HirExpr>,
}

/// The arm for the value that the test wants.
struct Good<'a> {
    /// What the arm calls the value, unless that is `_`.
    name: Option<&'a HirPattern>,
    body: &'a HirExpr,
}

fn check_match(
    found: &HirExpr,
    after: &After<'_>,
    program: &Program<'_>,
    ctx: &mut LintContext<'_>,
) {
    let Expr::Match { subject, arms } = &found.kind else {
        return;
    };
    let [first, second] = arms.as_slice() else {
        return;
    };
    let good = match (good_arm(first), good_arm(second)) {
        (Some(good), None) if fails(second, true) => good,
        (None, Some(good)) if fails(first, false) => good,
        _ => return,
    };
    if ctx.emit_warning(
        LintCode::L0032,
        found.span,
        "the other arm of this match only fails the test",
        "`#expect(false)` does not say what was wrong",
        "use `#require(...)`. It gives the value or ends the test, and shows what it found",
    ) && keeps_meaning(&good, after, program, ctx)
        && let Some(text) = replacement(found.span, subject.span, &good, ctx)
    {
        ctx.fix_around(LintCode::L0032, found.span, good.body.span, text);
    }
}

fn good_arm(arm: &HirMatchArm) -> Option<Good<'_>> {
    let Pattern::EnumCase {
        enum_def,
        case_name,
        args,
        ..
    } = &arm.pattern.kind
    else {
        return None;
    };
    let holds_value = (*enum_def == WellKnown::Optional.def_id() && case_name == "some")
        || (*enum_def == WellKnown::Result.def_id() && case_name == "ok");
    let [inside] = args.as_slice() else {
        return None;
    };
    (holds_value && arm.guard.is_none() && always_matches(inside)).then_some(Good {
        name: (!matches!(inside.kind, Pattern::Wildcard)).then_some(inside),
        body: &arm.body,
    })
}

/// Whether this arm takes every value that the good one leaves, and only fails.
fn fails(arm: &HirMatchArm, is_last: bool) -> bool {
    let takes_rest = match &arm.pattern.kind {
        Pattern::Wildcard => is_last,
        Pattern::Literal(HirPatLiteral::Nil) => true,
        Pattern::EnumCase {
            enum_def,
            case_name,
            args,
            ..
        } => {
            args.iter().all(always_matches)
                && ((*enum_def == WellKnown::Optional.def_id() && case_name == "none")
                    || (*enum_def == WellKnown::Result.def_id() && case_name == "err"))
        }
        _ => false,
    };
    takes_rest
        && arm.guard.is_none()
        && match &arm.body.kind {
            Expr::Block(body) => match (body.stmts.as_slice(), &body.tail_expr) {
                ([], Some(only)) => is_failure(only),
                ([only], None) if matches!(&only.kind, Stmt::Expr(_)) => {
                    matches!(&only.kind, Stmt::Expr(only) if is_failure(only))
                }
                _ => only_fails(body),
            },
            _ => is_failure(&arm.body),
        }
}

/// Whether the code after the match does the same if the names of the arm
/// stay visible and their values stay alive.
fn keeps_meaning(
    good: &Good<'_>,
    after: &After<'_>,
    program: &Program<'_>,
    ctx: &LintContext<'_>,
) -> bool {
    if after.statements.is_empty() && after.tail.is_none() {
        return true;
    }
    let mut moved = Moved {
        ctx,
        first: None,
        names: BTreeSet::new(),
        plain: true,
        program,
    };
    match good.name {
        Some(pattern) => moved.add(pattern),
        // The match holds the value to its end, and `#require` does not.
        None => return false,
    }
    if let Expr::Block(body) = &good.body.kind {
        for statement in &body.stmts {
            match &statement.kind {
                Stmt::Let { pattern, .. } | Stmt::Var { pattern, .. } => moved.add(pattern),
                // Its task would be joined later.
                Stmt::ParLet { .. } => return false,
                Stmt::Guard { conditions, .. } => {
                    for condition in conditions {
                        match condition {
                            HirCondition::Expr(_) => {}
                            HirCondition::Case { pattern, .. } => {
                                moved.add(pattern);
                            }
                            // It has no span for its name.
                            HirCondition::Let { .. } => return false,
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let Some(first) = moved.first.filter(|_| moved.plain) else {
        return moved.first.is_none();
    };
    let mut later = Later {
        ctx,
        names: &moved.names,
        first,
        clash: false,
    };
    for statement in after.statements {
        visit::visit_stmt(statement, &mut later);
    }
    if let Some(tail) = after.tail {
        visit::visit_expr(tail, &mut later);
    }
    !later.clash
}

/// The names that leave the arm.
struct Moved<'a, 's> {
    ctx: &'a LintContext<'s>,
    program: &'a Program<'a>,
    /// Variables get their numbers in source order, so an outer one that the
    /// later code can mean has a lower number.
    first: Option<LocalId>,
    names: BTreeSet<&'a str>,
    /// Nothing happens when the last copy of a value ends.
    plain: bool,
}

impl Moved<'_, '_> {
    fn add(&mut self, pattern: &HirPattern) {
        match &pattern.kind {
            Pattern::Binding(local) => {
                self.first = Some(self.first.map_or(*local, |first| first.min(*local)));
                self.plain &= is_plain(&pattern.ty, self.program, &mut BTreeSet::new());
                match self.ctx.source_map.snippet(pattern.span) {
                    Some(name) => {
                        self.names.insert(name);
                    }
                    None => self.plain = false,
                }
            }
            Pattern::Tuple(parts) | Pattern::Or(parts) | Pattern::EnumCase { args: parts, .. } => {
                for part in parts {
                    self.add(part);
                }
            }
            Pattern::Wildcard | Pattern::Literal(_) | Pattern::Error => {}
        }
    }
}

/// Numbers, texts and what consists of them. Everything else may have a
/// `Drop`, or hold a file or a connection.
fn is_plain(ty: &Ty, program: &Program<'_>, seen: &mut BTreeSet<DefId>) -> bool {
    match ty {
        Ty::Void | Ty::Never | Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => true,
        Ty::Array(item) | Ty::Set(item) | Ty::Optional(item) => is_plain(item, program, seen),
        Ty::Dict(key, value) => is_plain(key, program, seen) && is_plain(value, program, seen),
        Ty::Result { ok, err } => is_plain(ok, program, seen) && is_plain(err, program, seen),
        Ty::Tuple(parts) => parts.iter().all(|part| is_plain(&part.ty, program, seen)),
        // Inside a declaration. The arguments are checked where it is used.
        Ty::Param { .. } => !seen.is_empty(),
        Ty::Struct { def, args } | Ty::Enum { def, args } => {
            if !args.iter().all(|arg| is_plain(arg, program, seen)) {
                return false;
            }
            if !seen.insert(*def) {
                return true;
            }
            if let Some(found) = program.structure(*def) {
                found
                    .fields
                    .iter()
                    .all(|field| is_plain(&field.ty, program, seen))
            } else if let Some(found) = program.enumeration(*def) {
                found
                    .cases
                    .iter()
                    .flat_map(|case| &case.payload)
                    .all(|part| is_plain(part, program, seen))
            } else {
                false
            }
        }
        _ => false,
    }
}

/// Looks for a use of an outer name that one of the moved names would hide.
struct Later<'a, 's> {
    ctx: &'a LintContext<'s>,
    names: &'a BTreeSet<&'a str>,
    first: LocalId,
    clash: bool,
}

impl Later<'_, '_> {
    fn mentions(&self, span: Span) -> bool {
        self.ctx.source_map.snippet(span).is_none_or(|text| {
            text.split(|c| !is_ident_continue(c))
                .any(|word| self.names.contains(word))
        })
    }

    fn target(&mut self, target: &HirAssignTarget, span: Span) {
        match target {
            HirAssignTarget::Local(local) if *local < self.first => {
                self.clash |= self.mentions(span);
            }
            HirAssignTarget::Tuple(parts) => {
                for part in parts {
                    self.target(part, span);
                }
            }
            _ => {}
        }
    }
}

impl<'h> Visitor<'h> for Later<'_, '_> {
    fn statement(&mut self, statement: &'h HirStmt) {
        if let Stmt::Assign { target, .. } = &statement.kind {
            self.target(target, statement.span);
        }
    }

    fn expression(&mut self, expr: &'h HirExpr) -> bool {
        self.clash |= match &expr.kind {
            Expr::Local(local) => *local < self.first && self.mentions(expr.span),
            // A constant is its value here, so only the text has its name. The
            // same goes for a function, called or not.
            _ => self.ctx.source_map.snippet(expr.span).is_none_or(|text| {
                let name = text.split(|c| !is_ident_continue(c)).next();
                name.is_some_and(|name| {
                    self.names.contains(name)
                        && (name.len() == text.len() || text[name.len()..].starts_with('('))
                })
            }),
        };
        !self.clash
    }
}

/// `let name = #require(subject)` and the body of the arm, one step further left.
fn replacement(
    found: Span,
    subject: Span,
    good: &Good<'_>,
    ctx: &LintContext<'_>,
) -> Option<String> {
    let map = ctx.source_map;
    let before = map.snippet(Span::new(found.file, BytePos::new(0), found.start))?;
    let line = before.rsplit('\n').next()?;
    let indent = &line[..line.len() - line.trim_start().len()];
    let subject = map.snippet(subject)?;
    let head = match good.name {
        Some(name) => format!("let {} = #require({subject})", map.snippet(name.span)?),
        None => format!("#require({subject})"),
    };
    let body = map.snippet(good.body.span)?;
    let body = match &good.body.kind {
        Expr::Block(_) => match body.strip_prefix('{') {
            Some(inside) => inside.strip_suffix('}')?,
            None => body,
        },
        _ => body,
    };
    if body.trim().is_empty() {
        return Some(head);
    }
    Some(format!("{head}\n{}", moved_left(found, body, indent)))
}

/// The lines of an arm with the indentation of the match. A line inside a text
/// literal stays as it is.
fn moved_left(found: Span, body: &str, indent: &str) -> String {
    let mut inside = Vec::new();
    for token in finch_syntax::lex(found.file, body, &mut DiagnosticBag::new()) {
        inside.push(token.span.range());
    }
    let mut lines = Vec::new();
    let mut start = 0;
    let mut own = None;
    for line in body.split('\n') {
        let is_text = (inside.iter()).any(|token| token.start < start && start < token.end);
        start += line.len() + 1;
        if is_text {
            lines.push(line.to_owned());
            continue;
        }
        let text = line.trim_start();
        let depth = line.len() - text.len();
        if text.is_empty() {
            lines.push(String::new());
            continue;
        }
        // The first line can stand behind the brace.
        if own.is_none() && !lines.is_empty() {
            own = Some(depth);
        }
        let more = depth.saturating_sub(own.unwrap_or(depth));
        lines.push(format!("{indent}{}{text}", " ".repeat(more)));
    }
    let first = lines.iter().position(|line| !line.is_empty()).unwrap_or(0);
    let last = lines.iter().rposition(|line| !line.is_empty()).unwrap_or(0);
    lines[first..=last].join("\n").trim_end().to_owned()
}
