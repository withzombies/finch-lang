//! Turn a checked expression into a constant value. Nothing here runs code
//! of the program, so there is an answer to every constant or a reason, at
//! the exact part, why the expression is not one.

use finch_diagnostics::Span;

use super::super::literals::written_form;
use super::super::making::is_made_empty;
use super::operators::{self, Stop};
use super::{equality, is_missing, saturation};
use crate::collect::SemaContext;
use crate::hir::{
    BinaryOp, CallTarget, ConstParts, ConstValue, FuncKind, HirExpr, HirExprKind, HirGenericParam,
};
use crate::ids::{DefId, WellKnown};
use crate::infer::properties::BuiltinProperty;
use crate::language_forms::FormTrait;
use crate::ty::{IntKind, Ty};

/// A constant that uses another one twice, and so on, would grow without end.
const MAX_PARTS: usize = 10_000;
/// Later passes walk a value recursively.
const MAX_LEVELS: usize = 64;
/// The constructors of `time.Duration` and the milliseconds of one unit.
const DURATION_UNITS: [(&str, i128); 4] = [
    ("milliseconds", 1),
    ("seconds", 1_000),
    ("minutes", 60_000),
    ("hours", 3_600_000),
];

/// What kind of advice helps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cause {
    /// A function would stop the program here too.
    Trap,
    /// The value would be, or would contain, a class or an actor.
    Object,
    /// The reason says what to write.
    Advised,
    /// Only a function can compute it.
    Other,
}

pub(super) enum Fault {
    /// Another diagnostic explains it.
    Reported,
    Refused {
        span: Span,
        reason: String,
        cause: Cause,
    },
}

type Evaluated<T = ConstValue> = Result<T, Fault>;

fn refuse<T>(span: Span, reason: impl Into<String>) -> Evaluated<T> {
    refuse_as(Cause::Other, span, reason)
}

fn refuse_as<T>(cause: Cause, span: Span, reason: impl Into<String>) -> Evaluated<T> {
    Err(Fault::Refused {
        span,
        reason: reason.into(),
        cause,
    })
}

/// The values that `expr` uses must be evaluated before.
pub(super) fn evaluate(ctx: &SemaContext, expr: &HirExpr) -> Evaluated {
    let mut evaluator = Evaluator {
        ctx,
        parts: 0,
        is_skipped: false,
    };
    evaluator.value(expr, 1)
}

/// The value of `expr` if it is an integer constant. Reports nothing: an
/// expression that is not a constant, or that would trap, has no value here.
pub(crate) fn integer(ctx: &SemaContext, expr: &HirExpr) -> Option<i128> {
    match evaluate(ctx, expr) {
        Ok(ConstValue::Int { value, .. }) => Some(value),
        _ => None,
    }
}

struct Evaluator<'a> {
    ctx: &'a SemaContext,
    parts: usize,
    /// Inside the right side of an `&&`, `||` or `??` that the left side decides.
    /// It has to be a constant, but nothing in it can stop the program.
    is_skipped: bool,
}

impl Evaluator<'_> {
    /// An operation that would stop the program. Where a function would never
    /// reach it, `instead` lets the check of the other parts go on.
    fn trap(&self, span: Span, reason: impl Into<String>, instead: ConstValue) -> Evaluated {
        if self.is_skipped {
            return Ok(instead);
        }
        refuse_as(Cause::Trap, span, reason)
    }

    fn finish(&self, outcome: Result<ConstValue, Stop>, span: Span) -> Evaluated {
        match outcome {
            Ok(value) => Ok(value),
            Err(Stop::Trap(kind, reason)) => {
                self.trap(span, reason, ConstValue::Int { kind, value: 0 })
            }
            Err(Stop::Unsupported(reason)) => refuse_as(Cause::Advised, span, reason),
        }
    }

    /// Count a part that is written here.
    fn count(&mut self, level: usize, span: Span) -> Evaluated<()> {
        self.parts += 1;
        if self.parts > MAX_PARTS {
            return refuse(
                span,
                format!("a constant can have at most {MAX_PARTS} parts"),
            );
        }
        if level > MAX_LEVELS {
            return refuse(
                span,
                format!("a constant can have at most {MAX_LEVELS} levels"),
            );
        }
        Ok(())
    }

    /// Count the parts of a value that already exists, before copying it.
    fn reuse(&mut self, value: &ConstValue, level: usize, span: Span) -> Evaluated {
        let mut pending = vec![(value, level)];
        while let Some((value, level)) = pending.pop() {
            self.count(level, span)?;
            pending.extend(value.children().into_iter().map(|part| (part, level + 1)));
        }
        Ok(value.clone())
    }

    fn value(&mut self, expr: &HirExpr, level: usize) -> Evaluated {
        let span = expr.span;
        self.count(level, span)?;
        match &expr.kind {
            HirExprKind::Error => Err(Fault::Reported),
            HirExprKind::IntLit { value, kind } => Ok(ConstValue::Int {
                kind: *kind,
                value: *value,
            }),
            HirExprKind::FloatLit(value) => Ok(ConstValue::FloatBits(value.to_bits())),
            HirExprKind::BoolLit(value) => Ok(ConstValue::Bool(*value)),
            HirExprKind::StringLit(text) => Ok(ConstValue::String(text.clone())),
            HirExprKind::Constant(value) => self.reuse(value, level, span),
            HirExprKind::NilLit => Ok(ConstValue::Nil),
            HirExprKind::Tuple(items) if items.is_empty() => Ok(ConstValue::Void),
            HirExprKind::Tuple(items) => Ok(ConstValue::Tuple(self.values(items, level)?)),
            HirExprKind::ArrayLit(items) => Ok(ConstValue::Array(self.values(items, level)?)),
            HirExprKind::DictLit(entries) => {
                let mut pairs = Vec::with_capacity(entries.len());
                for (key, value) in entries {
                    let constant = self.value(key, level + 1)?;
                    if let Err(reason) = equality::check_key(self.ctx, &constant) {
                        return refuse(key.span, reason);
                    }
                    pairs.push((constant, self.value(value, level + 1)?));
                }
                Ok(ConstValue::Dict(pairs))
            }
            HirExprKind::ModuleLet(id) => self.binding(*id, level, span),
            HirExprKind::EnumUnit { enum_def, tag, .. } => {
                Ok(if *enum_def == WellKnown::Optional.def_id() {
                    ConstValue::Nil
                } else {
                    ConstValue::EnumUnit {
                        enum_def: *enum_def,
                        tag: *tag,
                    }
                })
            }
            HirExprKind::Unary { op, operand } => {
                let operand = self.value(operand, level)?;
                self.finish(operators::unary(*op, &operand), span)
            }
            HirExprKind::Binary { op, lhs, rhs } => self.binary(*op, lhs, rhs, level, span),
            // `x == nil`, see `presence_test`.
            HirExprKind::FieldAccess {
                receiver,
                builtin: Some(test @ (BuiltinProperty::IsSome | BuiltinProperty::IsNone)),
                ..
            } => {
                let absent = self.value(receiver, level)? == ConstValue::Nil;
                Ok(ConstValue::Bool(
                    absent == (*test == BuiltinProperty::IsNone),
                ))
            }
            HirExprKind::Call {
                receiver,
                target,
                args,
                ..
            } => self.call(expr, target, receiver.as_deref(), args, level),
            HirExprKind::Closure { .. } => refuse(span, "a constant cannot hold a closure"),
            HirExprKind::FuncRef { .. } => refuse(span, "a constant cannot hold a function"),
            HirExprKind::ConvertFunction(inner) => self.value(inner, level),
            HirExprKind::BoxExistential { .. } => {
                refuse(span, "a constant cannot hold a value of a trait type")
            }
            HirExprKind::InterpolatedString(_) => refuse_as(
                Cause::Advised,
                span,
                "a constant cannot put values into a text; join constant texts with `+`, or make the text in a function",
            ),
            HirExprKind::If { .. } | HirExprKind::Match { .. } => refuse_as(
                Cause::Advised,
                span,
                "a constant cannot choose with `if` or `match`; write the value that it should have",
            ),
            _ => refuse(span, "expression is not a compile-time constant"),
        }
    }

    fn values(&mut self, items: &[HirExpr], level: usize) -> Evaluated<Vec<ConstValue>> {
        items
            .iter()
            .map(|item| self.value(item, level + 1))
            .collect()
    }

    fn binding(&mut self, id: DefId, level: usize, span: Span) -> Evaluated {
        let Some(info) = self.ctx.module_lets.get(&id) else {
            return Err(Fault::Reported);
        };
        // Each of these bindings gets its own error, which is the one to fix.
        // `check_module_level_state` reports it after all modules are checked.
        if info.is_var || info.const_error.is_some() {
            return Err(Fault::Reported);
        }
        let name = self.ctx.binding_name(id);
        match &info.const_val {
            Some(ConstValue::ModuleAtomic { .. } | ConstValue::ModuleService { .. }) => refuse(
                span,
                format!("`{name}` is state of the process, and a constant cannot hold it"),
            ),
            Some(value) => self.reuse(value, level, span),
            // Only a binding without a recorded reason gets here, such as one
            // of another package.
            None => refuse(
                span,
                format!("binding `{name}` does not have a compile-time constant value"),
            ),
        }
    }

    fn binary(
        &mut self,
        op: BinaryOp,
        lhs: &HirExpr,
        rhs: &HirExpr,
        level: usize,
        span: Span,
    ) -> Evaluated {
        let left = self.value(lhs, level)?;
        let decides = match op {
            BinaryOp::And => left == ConstValue::Bool(false),
            BinaryOp::Or => left == ConstValue::Bool(true),
            BinaryOp::Coalesce => left != ConstValue::Nil,
            _ => false,
        };
        let outer = self.is_skipped;
        self.is_skipped |= decides;
        let right = self.value(rhs, level);
        self.is_skipped = outer;
        let right = right?;
        if op == BinaryOp::Coalesce {
            return match left {
                ConstValue::OptionalSome(value) => Ok(*value),
                ConstValue::Nil => Ok(right),
                _ => Err(Fault::Reported),
            };
        }
        if !matches!(op, BinaryOp::Eq | BinaryOp::Ne) {
            return self.finish(operators::binary(op, left, &right), span);
        }
        let same = match operators::same_float(&left, &right) {
            Some(same) => Ok(same),
            None => equality::equals(self.ctx, &left, &right),
        };
        match same {
            Ok(same) => Ok(ConstValue::Bool(same == (op == BinaryOp::Eq))),
            Err(reason) => refuse(span, reason),
        }
    }

    fn call(
        &mut self,
        call: &HirExpr,
        target: &CallTarget,
        receiver: Option<&HirExpr>,
        args: &[HirExpr],
        level: usize,
    ) -> Evaluated {
        let span = call.span;
        match target {
            CallTarget::StructInit {
                struct_def,
                supplied_fields,
                ..
            } => self.structure(*struct_def, supplied_fields, args, level, span),
            CallTarget::EnumVariant { enum_def, .. }
                if *enum_def == WellKnown::Optional.def_id() =>
            {
                match args {
                    [value] => Ok(ConstValue::OptionalSome(Box::new(
                        self.value(value, level + 1)?,
                    ))),
                    _ => Err(Fault::Reported),
                }
            }
            CallTarget::EnumVariant { enum_def, tag } => {
                self.enum_case(*enum_def, *tag, args, level)
            }
            CallTarget::NumericConversion(mode) => {
                let [arg] = args else {
                    return Err(Fault::Reported);
                };
                let value = self.value(arg, level)?;
                self.finish(operators::convert(*mode, &value, &call.ty), span)
            }
            CallTarget::ClassInit { class_def, .. } => self.object(*class_def, span),
            CallTarget::Direct { def_id, .. } if *def_id == WellKnown::SetCtor.def_id() => {
                Ok(ConstValue::EmptySet)
            }
            CallTarget::Direct { def_id, .. } => {
                if let (Some(receiver), Some(op)) = (receiver, WellKnown::from_def_id(*def_id))
                    && saturation::folds(op)
                {
                    return self.saturating(op, receiver, args, level, span);
                }
                if let ([count], Some(unit)) = (args, self.duration_unit(*def_id)) {
                    return self.duration(count, unit, level, span);
                }
                self.function(*def_id, call)
            }
            CallTarget::TraitConformance { method_def, .. }
            | CallTarget::GenericTrait { method_def, .. }
                if args.is_empty() && self.is_zero(*method_def) =>
            {
                match &call.ty {
                    Ty::Int(kind) => Ok(ConstValue::Int {
                        kind: *kind,
                        value: 0,
                    }),
                    Ty::Float64 => Ok(ConstValue::FloatBits(0.0_f64.to_bits())),
                    ty if ty.nominal_def() == Some(WellKnown::Duration.def_id()) => {
                        Ok(duration_of(IntKind::Int, 0))
                    }
                    _ => self.function(*method_def, call),
                }
            }
            CallTarget::TraitConformance { method_def, .. }
            | CallTarget::GenericTrait { method_def, .. }
            | CallTarget::ExistentialWitness { method_def, .. } => self.function(*method_def, call),
            CallTarget::Error => Err(Fault::Reported),
            CallTarget::StructCopy { .. } => {
                let reason = "a constant cannot call `copy`; write the whole value";
                refuse_as(Cause::Advised, span, reason)
            }
            CallTarget::Indirect | CallTarget::ExternalFfi { .. } => refuse(
                span,
                "runtime function calls are not allowed in compile-time constant expressions",
            ),
        }
    }

    /// `zero()` of the standard trait. Those of the language and of
    /// `time.Duration` have a value that is known here.
    fn is_zero(&self, method: DefId) -> bool {
        method == WellKnown::ZeroZeroMethod.def_id()
            || self.ctx.funcs.get(&method).is_some_and(|sig| {
                sig.trait_def == Some(WellKnown::Zero.def_id()) && sig.name == "zero"
            })
    }

    /// The milliseconds of `time.Duration.seconds` and its other units.
    fn duration_unit(&self, function: DefId) -> Option<i128> {
        let duration = WellKnown::Duration.def_id();
        let own = self.ctx.inherent_methods.get(&duration)?;
        let name = &self.ctx.funcs.get(&function)?.name;
        let unit = DURATION_UNITS.iter().find(|(unit, _)| unit == name)?;
        own.contains(&function).then_some(unit.1)
    }

    /// The same value that the Finch code of the unit computes.
    fn duration(&mut self, count: &HirExpr, unit: i128, level: usize, span: Span) -> Evaluated {
        let ConstValue::Int { value, kind } = self.value(count, level)? else {
            return refuse(count.span, "expected an integer constant");
        };
        if value < 0 {
            let none = duration_of(kind, 0);
            return self.trap(count.span, "a duration cannot be negative", none);
        }
        let millis = value.checked_mul(unit);
        let Some(value) = millis.filter(|millis| kind.fits_i128(*millis)) else {
            let none = duration_of(kind, 0);
            return self.trap(span, "the duration does not fit in milliseconds", none);
        };
        Ok(duration_of(kind, value))
    }

    /// Say which code the call would run.
    fn function(&self, id: DefId, call: &HirExpr) -> Evaluated {
        if let HirExprKind::Call { callee: None, .. } = &call.kind
            && matches!(call.ty, Ty::Array(_))
        {
            return refuse_as(
                Cause::Advised,
                call.span,
                "a constant cannot join lists; write one list with all items",
            );
        }
        let of_trait = match &call.kind {
            HirExprKind::Call {
                target: CallTarget::TraitConformance { trait_def, .. },
                ..
            } => self.ctx.form_trait(*trait_def),
            _ => None,
        };
        if of_trait.is_some_and(FormTrait::is_literal) || written_form(call).is_some() {
            let (ty, from) = (self.ctx.display_ty(&call.ty), self.ctx.def_name(id));
            // An empty literal would not be a call here.
            let made_empty = |def| {
                let home = self.ctx.def_module(def);
                home.is_some_and(|home| is_made_empty(self.ctx, home, def))
            };
            let has_items =
                matches!(call.ty, Ty::Set(_)) || call.ty.nominal_def().is_some_and(made_empty);
            return refuse(
                call.span,
                if has_items {
                    format!(
                        "only the empty literal of `{ty}` is a constant, and one with items runs the function `{from}` of the type"
                    )
                } else {
                    format!(
                        "a literal of `{ty}` runs the function `{from}` of the type, and a constant cannot run code"
                    )
                },
            );
        }
        let is_init = self
            .ctx
            .funcs
            .get(&id)
            .is_some_and(|f| f.kind == FuncKind::Init);
        match call.ty.nominal_def() {
            Some(owner) if is_init && self.ctx.classes.contains_key(&owner) => {
                self.object(owner, call.span)
            }
            Some(owner) if is_init => refuse(
                call.span,
                format!(
                    "`{}` has its own `init`, and a constant cannot run code",
                    self.ctx.def_name(owner)
                ),
            ),
            // `Mutex(0)` and the other types of the runtime.
            Some(owner) if owner == id => Err(Fault::Refused {
                span: call.span,
                reason: format!(
                    "`{}` makes an object, and a constant cannot hold one",
                    self.ctx.def_name(owner)
                ),
                cause: Cause::Object,
            }),
            _ => refuse(
                call.span,
                format!(
                    "`{}` is a function, and a constant cannot run code",
                    self.ctx.def_name(id)
                ),
            ),
        }
    }

    fn object(&self, class: DefId, span: Span) -> Evaluated {
        let kind = self.ctx.type_keyword(class);
        let article = if kind == "actor" { "an" } else { "a" };
        Err(Fault::Refused {
            span,
            reason: format!(
                "`{}` is {article} {kind}, and a constant cannot hold an object",
                self.ctx.def_name(class)
            ),
            cause: Cause::Object,
        })
    }

    fn structure(
        &mut self,
        struct_def: DefId,
        supplied: &[usize],
        args: &[HirExpr],
        level: usize,
        span: Span,
    ) -> Evaluated {
        let ctx = self.ctx;
        let Some(declared) = ctx.structs.get(&struct_def) else {
            return Err(Fault::Reported);
        };
        let mut values = Vec::with_capacity(declared.fields.len());
        for (index, field) in declared.fields.iter().enumerate() {
            let given = supplied.iter().position(|&i| i == index);
            let value = match given.and_then(|i| args.get(i)) {
                Some(arg) => self.value(arg, level + 1)?,
                // A default without a value has its own diagnostic.
                None => match &field.default_const {
                    Some(value) => self.reuse(value, level + 1, span)?,
                    None => return Err(Fault::Reported),
                },
            };
            values.push((field.ty.clone(), value));
        }
        Ok(ConstValue::Struct {
            struct_def,
            parts: parts(&declared.generics, values),
        })
    }

    fn enum_case(
        &mut self,
        enum_def: DefId,
        tag: u32,
        args: &[HirExpr],
        level: usize,
    ) -> Evaluated {
        let ctx = self.ctx;
        let Some((declared, case)) = ctx
            .enums
            .get(&enum_def)
            .and_then(|e| Some((e, e.cases.iter().find(|c| c.tag == tag)?)))
            .filter(|(_, case)| case.payload.len() == args.len())
        else {
            return Err(Fault::Reported);
        };
        let mut values = Vec::with_capacity(args.len());
        for (index, (arg, ty)) in args.iter().zip(&case.payload).enumerate() {
            let value = if is_missing(arg) {
                match case.default_at(index).and_then(|d| d.value.as_ref()) {
                    Some(value) => self.reuse(value, level + 1, arg.span)?,
                    None => return Err(Fault::Reported),
                }
            } else {
                self.value(arg, level + 1)?
            };
            values.push((ty.clone(), value));
        }
        Ok(ConstValue::EnumCase {
            enum_def,
            tag,
            parts: parts(&declared.generics, values),
        })
    }

    fn saturating(
        &mut self,
        op: WellKnown,
        receiver: &HirExpr,
        args: &[HirExpr],
        level: usize,
        span: Span,
    ) -> Evaluated {
        let ConstValue::Int { kind, value } = self.value(receiver, level)? else {
            return refuse(receiver.span, "expected an integer receiver");
        };
        let argument = match args.first() {
            Some(arg) => match self.value(arg, level)? {
                ConstValue::Int { value, .. } => value,
                _ => return refuse(arg.span, "expected an integer argument"),
            },
            None => 0,
        };
        match saturation::fold(op, kind, value, argument) {
            Some(Ok(value)) => Ok(ConstValue::Int { kind, value }),
            Some(Err(reason)) => self.trap(span, reason, ConstValue::Int { kind, value: 0 }),
            None => refuse(span, "expression is not a compile-time constant"),
        }
    }
}

fn parts(generics: &[HirGenericParam], values: Vec<(Ty, ConstValue)>) -> ConstParts {
    ConstParts {
        params: generics.iter().map(|g| g.id).collect(),
        values,
    }
}

/// A `time.Duration` of so many milliseconds.
fn duration_of(kind: IntKind, value: i128) -> ConstValue {
    ConstValue::Struct {
        struct_def: WellKnown::Duration.def_id(),
        parts: parts(&[], vec![(Ty::Int(kind), ConstValue::Int { kind, value })]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::ModuleId;

    #[test]
    #[cfg_attr(miri, ignore = "loading a package looks its paths up on disk")]
    fn every_unit_is_a_public_function_of_duration() {
        let names = DURATION_UNITS.map(|(name, _)| name);
        let ctx = crate::toolchain_names::assert_public(ModuleId::STD_TIME, &names);
        let own = &ctx.inherent_methods[&WellKnown::Duration.def_id()];
        for name in names {
            assert!(own.iter().any(|id| ctx.funcs[id].name == name), "{name}");
        }
    }
}
