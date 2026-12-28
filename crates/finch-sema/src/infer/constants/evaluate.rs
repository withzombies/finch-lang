//! Turn a checked expression into a constant value. Nothing here runs code
//! of the program, so there is an answer to every constant or a reason, at
//! the exact part, why the expression is not one.

use finch_diagnostics::Span;

use super::super::literals::written_form;
use super::super::making::is_made_empty;
use super::{equality, is_missing, saturation};
use crate::collect::SemaContext;
use crate::hir::{
    BinaryOp, CallTarget, ConstParts, ConstValue, FuncKind, HirExpr, HirExprKind, HirGenericParam,
    NumericConversion, UnaryOp,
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

pub(super) enum Fault {
    /// Another diagnostic explains it.
    Reported,
    Refused {
        span: Span,
        reason: String,
        /// The value would be, or would contain, a class or an actor.
        is_object: bool,
    },
}

type Evaluated<T = ConstValue> = Result<T, Fault>;

fn refuse<T>(span: Span, reason: impl Into<String>) -> Evaluated<T> {
    Err(Fault::Refused {
        span,
        reason: reason.into(),
        is_object: false,
    })
}

/// The values that `expr` uses must be evaluated before.
pub(super) fn evaluate(ctx: &SemaContext, expr: &HirExpr) -> Evaluated {
    let mut evaluator = Evaluator { ctx, parts: 0 };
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
}

impl Evaluator<'_> {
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
            HirExprKind::Unary { op, operand } => self.unary(*op, operand, level, span),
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
            HirExprKind::InterpolatedString(_) => refuse(
                span,
                "a constant cannot put text together, and this text has values in it",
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
        let name = self.ctx.binding_name(id);
        if info.is_var {
            return refuse(
                span,
                format!("cannot reference mutable binding `{name}` in a constant expression"),
            );
        }
        match &info.const_val {
            Some(ConstValue::ModuleAtomic { .. } | ConstValue::ModuleService { .. }) => refuse(
                span,
                format!("`{name}` is state of the process, and a constant cannot hold it"),
            ),
            Some(value) => self.reuse(value, level, span),
            None if info.failed_dependency() => Err(Fault::Reported),
            None => refuse(
                span,
                format!("binding `{name}` does not have a compile-time constant value"),
            ),
        }
    }

    fn unary(&mut self, op: UnaryOp, operand: &HirExpr, level: usize, span: Span) -> Evaluated {
        match (op, self.value(operand, level)?) {
            (UnaryOp::Neg, ConstValue::Int { kind, value }) => {
                match value.checked_neg().filter(|n| kind.fits_i128(*n)) {
                    Some(value) => Ok(ConstValue::Int { kind, value }),
                    None => refuse(span, format!("negation overflows `{kind}`")),
                }
            }
            (UnaryOp::Neg, ConstValue::FloatBits(bits)) => {
                Ok(ConstValue::FloatBits((-f64::from_bits(bits)).to_bits()))
            }
            (UnaryOp::Not, ConstValue::Bool(b)) => Ok(ConstValue::Bool(!b)),
            _ => refuse(span, "unsupported unary operator in constant expression"),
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
        let right = self.value(rhs, level)?;
        match (op, left, right) {
            (op, ConstValue::Int { kind, value: a }, ConstValue::Int { value: b, .. })
                if !matches!(op, BinaryOp::Eq | BinaryOp::Ne) =>
            {
                match arithmetic(op, kind, a, b) {
                    Ok(value) => Ok(ConstValue::Int { kind, value }),
                    Err(reason) => refuse(span, reason),
                }
            }
            (BinaryOp::And, ConstValue::Bool(a), ConstValue::Bool(b)) => {
                Ok(ConstValue::Bool(a && b))
            }
            (BinaryOp::Or, ConstValue::Bool(a), ConstValue::Bool(b)) => {
                Ok(ConstValue::Bool(a || b))
            }
            (BinaryOp::Eq | BinaryOp::Ne, a, b) => match equality::equals(self.ctx, &a, &b) {
                Ok(same) => Ok(ConstValue::Bool(same == (op == BinaryOp::Eq))),
                Err(reason) => refuse(span, reason),
            },
            _ => refuse(span, "unsupported binary operation in constant expression"),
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
            CallTarget::NumericConversion(NumericConversion::Checked) => {
                let ([arg], Ty::Int(kind)) = (args, &call.ty) else {
                    return refuse(span, "expected an integer constant");
                };
                match self.value(arg, level)? {
                    ConstValue::Int { value, .. } if kind.fits_i128(value) => {
                        Ok(ConstValue::Int { kind: *kind, value })
                    }
                    ConstValue::Int { .. } => {
                        refuse(span, format!("integer conversion overflows `{kind}`"))
                    }
                    _ => refuse(arg.span, "expected an integer constant"),
                }
            }
            CallTarget::NumericConversion(_) => {
                refuse(span, "this conversion is not possible in a constant")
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
                refuse(span, "a constant cannot call `copy`; write the whole value")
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
            return refuse(count.span, "a duration cannot be negative");
        }
        let millis = value.checked_mul(unit);
        let Some(value) = millis.filter(|millis| kind.fits_i128(*millis)) else {
            return refuse(span, "the duration does not fit in milliseconds");
        };
        Ok(duration_of(kind, value))
    }

    /// Say which code the call would run.
    fn function(&self, id: DefId, call: &HirExpr) -> Evaluated {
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
                is_object: true,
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
            is_object: true,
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
            Some(Err(reason)) => refuse(span, reason),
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

/// The checked operators trap where these return a reason.
fn arithmetic(op: BinaryOp, kind: IntKind, a: i128, b: i128) -> Result<i128, String> {
    let checked = |result: Option<i128>, name: &str| {
        result
            .filter(|n| kind.fits_i128(*n))
            .ok_or_else(|| format!("constant {name} overflows `{kind}`"))
    };
    match op {
        BinaryOp::Add => checked(a.checked_add(b), "addition"),
        BinaryOp::Sub => checked(a.checked_sub(b), "subtraction"),
        BinaryOp::Mul => checked(a.checked_mul(b), "multiplication"),
        BinaryOp::Div if b == 0 => Err("division by zero in constant expression".into()),
        BinaryOp::Div => checked(a.checked_div(b), "division"),
        BinaryOp::Rem if b == 0 => Err("remainder by zero in constant expression".into()),
        // Finch checks the quotient for both / and %. It can overflow the
        // operand width even when a % b is zero.
        BinaryOp::Rem => {
            checked(a.checked_div(b), "remainder").and(checked(a.checked_rem(b), "remainder"))
        }
        BinaryOp::WrapAdd => Ok(kind.wrap_i128(a.wrapping_add(b))),
        BinaryOp::WrapSub => Ok(kind.wrap_i128(a.wrapping_sub(b))),
        BinaryOp::WrapMul => Ok(kind.wrap_i128(a.wrapping_mul(b))),
        _ => Err("unsupported binary operation in constant expression".into()),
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
