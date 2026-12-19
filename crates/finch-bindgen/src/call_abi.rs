//! The binding summary determines both sides of the call. Expand the Finch
//! surface signature once, including the receiver, presence flags, lengths
//! and trailing out-pointers. Keep Rust integer signedness through codegen.

use crate::inventory::FinchType;
use crate::summary::{
    ExportedFunctionSummary, ParamOwnership as Param, ReceiverOwnership as Receiver,
};
use finch_sema::module_loader::{RustFunctionAbi, RustSlot as Slot};

pub(crate) fn signature(function: &ExportedFunctionSummary) -> RustFunctionAbi {
    let mut call = RustFunctionAbi {
        blocking: function.execution_mode == crate::summary::ExecutionMode::Blocking,
        ..Default::default()
    };
    if let Some(receiver) = function.receiver_ownership {
        call.params.push(Slot::Pointer);
        match receiver {
            Receiver::Consumed => call.consumed.push(0),
            Receiver::BorrowedMut => call.exclusive.push(0),
            _ => {}
        }
    }
    let base = usize::from(function.receiver_ownership.is_some());
    for (index, param) in function.params.iter().enumerate() {
        match param.ownership {
            Param::ConsumedHandle | Param::OptionalConsumedHandle => {
                call.consumed.push(base + index)
            }
            Param::BorrowedHandleMut | Param::OptionalBorrowedHandleMut => {
                call.exclusive.push(base + index)
            }
            _ => {}
        }
        let leaf = if let FinchType::Optional(inner) = &param.finch_type {
            call.params.push(Slot::U8);
            inner.as_ref()
        } else {
            &param.finch_type
        };
        if matches!(leaf, FinchType::String | FinchType::Bytes) {
            call.params.extend([Slot::Pointer, Slot::U64]);
        } else {
            call.params.extend(direct(leaf));
        }
    }
    call.result = match &function.return_type {
        FinchType::String | FinchType::Bytes => {
            call.params.push(Slot::Pointer);
            None
        }
        FinchType::Optional(inner) => {
            output(&mut call.params, inner);
            Some(Slot::U8)
        }
        FinchType::Result { ok, err } => {
            output(&mut call.params, ok);
            output(&mut call.params, err);
            Some(Slot::U8)
        }
        leaf => direct(leaf),
    };
    call
}

fn output(params: &mut Vec<Slot>, ty: &FinchType) {
    match ty {
        FinchType::Void => {}
        FinchType::Optional(inner) => {
            params.push(Slot::Pointer);
            output(params, inner);
        }
        _ => params.push(Slot::Pointer),
    }
}

fn direct(ty: &FinchType) -> Option<Slot> {
    Some(match ty {
        FinchType::Int8 => Slot::I8,
        FinchType::Int16 => Slot::I16,
        FinchType::Int32 => Slot::I32,
        FinchType::Int => Slot::I64,
        FinchType::UInt8 => Slot::U8,
        FinchType::UInt16 => Slot::U16,
        FinchType::UInt32 => Slot::U32,
        FinchType::UInt => Slot::U64,
        FinchType::Bool => Slot::Bool,
        FinchType::Float64 => Slot::F64,
        FinchType::Opaque(_) => Slot::Pointer,
        FinchType::Void
        | FinchType::String
        | FinchType::Bytes
        | FinchType::Optional(_)
        | FinchType::Result { .. } => return None,
    })
}
/// Parameters are kept as name/type pairs until the wrapper agrees with the
/// contract used by codegen. Do this before writing any generated source.
#[derive(Default)]
pub(crate) struct WrapperParams(Vec<(String, String)>);

impl WrapperParams {
    pub(crate) fn push(&mut self, name: impl Into<String>, ty: impl ToString) {
        self.0.push((name.into(), ty.to_string()));
    }

    pub(crate) fn checked_declaration(
        self,
        package: &str,
        function: &ExportedFunctionSummary,
        ret: &str,
    ) -> Result<String, crate::BindgenError> {
        let contract = signature(function);
        let inputs_match = self.0.len() == contract.params.len()
            && self
                .0
                .iter()
                .zip(&contract.params)
                .all(|((_, ty), &slot)| matches_slot(ty, slot));
        let result_matches = match contract.result {
            Some(slot) => matches_slot(ret, slot),
            None => ret == "()",
        };
        if !inputs_match || !result_matches {
            return Err(crate::BindgenError::InvalidContract {
                package: package.to_owned(),
                message: format!(
                    "generated C signature for `{}` differs from its Finch binding",
                    function.rust_path
                ),
            });
        }
        Ok(self
            .0
            .into_iter()
            .map(|(name, ty)| format!("{name}: {ty}"))
            .collect::<Vec<_>>()
            .join(", "))
    }
}

fn matches_slot(rust_ty: &str, slot: Slot) -> bool {
    match slot {
        Slot::I8 => rust_ty == "i8",
        Slot::I16 => rust_ty == "i16",
        Slot::I32 => rust_ty == "i32",
        Slot::I64 => matches!(rust_ty, "isize" | "i64"),
        Slot::U8 => rust_ty == "u8",
        Slot::U16 => rust_ty == "u16",
        Slot::U32 => rust_ty == "u32",
        Slot::U64 => matches!(rust_ty, "usize" | "u64"),
        Slot::Bool => rust_ty == "bool",
        Slot::F64 => rust_ty == "f64",
        Slot::Pointer => rust_ty.starts_with("*mut ") || rust_ty.starts_with("*const "),
    }
}
