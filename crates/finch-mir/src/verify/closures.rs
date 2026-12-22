//! A closure can cross several helpers before its first call. Verify its
//! signature at each typed boundary, independently of where it was created.

use super::compatible_value;
use crate::{
    AggregateKind, ClosureAbi, MirCallee, MirFunction, MirModule, MirType, Operand, Place, Rvalue,
};

type Check = Result<(), &'static str>;

fn accepts(module: &MirModule, f: &MirFunction, expected: &MirType, value: &Operand) -> bool {
    match value {
        Operand::Const(c) => compatible_value(expected, &c.ty()),
        Operand::Move(p) | Operand::Copy(p) => module
            .place_ty_ref(f, p)
            .is_some_and(|actual| compatible_value(expected, actual)),
    }
}

// A tuple or collection type can itself contain two otherwise identical
// closure signatures with different conventions. Nominal fields are
// checked at construction and on writes to their projected places.
fn carries_closure(ty: &MirType) -> bool {
    match ty {
        MirType::Closure { .. } => true,
        MirType::Tuple(fields) => fields.iter().any(carries_closure),
        MirType::Array(t) | MirType::Set(t) | MirType::Stream(t) => carries_closure(t),
        MirType::Dict(k, v) => carries_closure(k) || carries_closure(v),
        _ => false,
    }
}

fn check_value(module: &MirModule, f: &MirFunction, expected: &MirType, op: &Operand) -> Check {
    if carries_closure(expected) && !accepts(module, f, expected, op) {
        return Err("closure value has an incompatible signature or calling convention");
    }
    Ok(())
}

pub(super) fn assignment(
    module: &MirModule,
    f: &MirFunction,
    dest: &Place,
    value: &Rvalue,
    promoted: bool,
) -> Check {
    let Some(ty) = module.place_ty_ref(f, dest) else {
        return Ok(());
    };
    match value {
        Rvalue::AllocClosure { func, captures } => {
            let MirType::Closure {
                abi,
                params,
                ret,
                is_send,
            } = ty
            else {
                return Err("AllocClosure requires a closure destination");
            };
            if *is_send {
                return Err("a new closure has to be promoted before it becomes sendable");
            }
            let entry = module.function(*func).ok_or("unknown closure entry")?;
            if !abi.matches_entry(entry) {
                return Err("closure entry calling convention or error payload mismatch");
            }
            let (&env, inputs) = entry
                .params
                .split_first()
                .ok_or("missing closure environment parameter")?;
            if entry.actor_guard.is_some()
                || entry.return_ty != **ret
                || inputs.len() != params.len()
                || !inputs
                    .iter()
                    .zip(params)
                    .all(|(&id, ty)| entry.local_decl(id).is_some_and(|p| p.ty == *ty))
            {
                return Err("closure entry signature mismatch");
            }
            match entry.local_decl(env).map(|d| &d.ty) {
                Some(MirType::RawPtr) if captures.is_empty() => {}
                Some(MirType::Class(id))
                    if !captures.is_empty()
                        && module.class_def(*id).is_some_and(|class| {
                            class.fields.len() == captures.len()
                                && class.fields.iter().zip(captures).all(|(field, op)| {
                                    !field.is_weak && accepts(module, f, &field.ty, op)
                                })
                        }) => {}
                _ => return Err("closure captures do not match the entry environment"),
            }
        }
        // Atomic counts for the whole environment earn the `& Send` type.
        Rvalue::Use(op) if promoted && ty.is_closure() => {
            check_value(module, f, &ty.clone().without_send(), op)?;
        }
        Rvalue::Use(op) => check_value(module, f, ty, op)?,
        Rvalue::AllocClass { fields, .. }
        | Rvalue::Aggregate {
            operands: fields, ..
        } => {
            for (i, op) in fields.iter().enumerate() {
                let expected = match (ty, value) {
                    (MirType::Tuple(types), _) => types.get(i),
                    (MirType::Struct(id), _) => module
                        .struct_def(*id)
                        .and_then(|d| d.fields.get(i))
                        .map(|field| &field.ty),
                    (MirType::Class(id), _) => module
                        .class_def(*id)
                        .and_then(|d| d.fields.get(i))
                        .map(|field| &field.ty),
                    (MirType::Array(elem), _) => Some(elem.as_ref()),
                    (
                        MirType::Enum(id),
                        Rvalue::Aggregate {
                            kind: AggregateKind::Enum { tag, .. },
                            ..
                        },
                    ) => module
                        .enum_def(*id)
                        .and_then(|d| d.variant_by_tag(*tag))
                        .and_then(|v| v.fields.get(i)),
                    _ => None,
                };
                if let Some(expected) = expected {
                    check_value(module, f, expected, op)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn call(
    module: &MirModule,
    f: &MirFunction,
    callee: &MirCallee,
    args: &[Operand],
    has_outcome_edge: bool,
) -> Check {
    let id = match callee {
        MirCallee::Closure(place) => {
            let Some(MirType::Closure { abi, params, .. }) = module.place_ty_ref(f, place) else {
                return Err("closure call requires a closure place");
            };
            match (abi, has_outcome_edge) {
                (ClosureAbi::Direct, true) => {
                    return Err("direct closure call cannot have an error or cancellation edge");
                }
                (ClosureAbi::Outcome(_), false) => {
                    return Err("outcome closure call requires an error or cancellation edge");
                }
                _ => {}
            }
            if params.len() != args.len()
                || !params
                    .iter()
                    .zip(args)
                    .all(|(ty, op)| accepts(module, f, ty, op))
            {
                return Err("closure argument signature mismatch");
            }
            return Ok(());
        }
        MirCallee::Direct(id) => Some(*id),
        MirCallee::Witness { table, slot } => module
            .witness_table(*table)
            .and_then(|w| w.methods.get(*slot))
            .copied(),
        MirCallee::FnPtr(p) => {
            if let Some(MirType::FnPtr { params, .. }) = module.place_ty_ref(f, p) {
                for (ty, op) in params.iter().zip(args) {
                    check_value(module, f, ty, op)?;
                }
            }
            None
        }
        _ => None,
    };
    if let Some(target) = id.and_then(|id| {
        if id == f.id {
            Some(f)
        } else {
            module.function(id)
        }
    }) {
        for (&param, op) in target.params.iter().zip(args) {
            if let Some(local) = target.local_decl(param) {
                check_value(module, f, &local.ty, op)?;
            }
        }
    }
    Ok(())
}
