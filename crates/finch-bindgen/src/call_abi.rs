//! The wrapper's C parameter list determines both sides of the call. The
//! shim generator builds it once from the Rust types, with the receiver,
//! presence flags, lengths and trailing out-pointers. The wrapper prints its
//! declaration from the list and codegen passes the slots of the same list.
//! Keep Rust integer signedness through codegen.

use core::fmt;

use crate::inventory::RustType;
use crate::summary::{
    ExecutionMode, ExportedParamSummary, ParamOwnership as Param, ReceiverOwnership as Receiver,
};
use finch_sema::module_loader::{RustFunctionAbi, RustSlot as Slot};

/// One C parameter or return type: the machine slot that codegen passes and
/// the Rust type that the wrapper declares for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CType {
    slot: Slot,
    text: String,
}

impl CType {
    /// A fixed-width value passed in a register, or `None` for another type.
    pub(crate) fn scalar(ty: &RustType) -> Option<Self> {
        let slot = match ty {
            RustType::I8 => Slot::I8,
            RustType::I16 => Slot::I16,
            RustType::I32 => Slot::I32,
            RustType::I64 | RustType::Isize => Slot::I64,
            RustType::U8 => Slot::U8,
            RustType::U16 => Slot::U16,
            RustType::U32 => Slot::U32,
            RustType::U64 | RustType::Usize => Slot::U64,
            RustType::Bool => Slot::Bool,
            RustType::F64 => Slot::F64,
            _ => return None,
        };
        Some(Self {
            slot,
            text: ty.to_string(),
        })
    }

    /// A raw pointer, written in full: `*const u8` or `*mut FinchOwnedBuf`.
    pub(crate) fn pointer(text: impl Into<String>) -> Self {
        Self {
            slot: Slot::Pointer,
            text: text.into(),
        }
    }

    /// The opaque handle of a shared borrow, or of an exclusive or owned one.
    pub(crate) fn handle(shared: bool) -> Self {
        Self::pointer(if shared { "*const u8" } else { "*mut u8" })
    }

    /// The byte length that follows the pointer of a span.
    pub(crate) fn len() -> Self {
        Self {
            slot: Slot::U64,
            text: "usize".into(),
        }
    }

    /// The presence flag before an optional argument, and the returned tag.
    pub(crate) fn flag() -> Self {
        Self {
            slot: Slot::U8,
            text: "u8".into(),
        }
    }
}

impl fmt::Display for CType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

/// The wrapper's parameters in call order.
#[derive(Debug, Default)]
pub(crate) struct WrapperParams(Vec<(String, CType)>);

impl WrapperParams {
    pub(crate) fn push(&mut self, name: impl Into<String>, ty: CType) {
        self.0.push((name.into(), ty));
    }

    pub(crate) fn declaration(&self) -> String {
        self.0
            .iter()
            .map(|(name, ty)| format!("{name}: {ty}"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Whether `call` passes exactly these parameters and takes this result.
    pub(crate) fn passes(&self, result: Option<&CType>, call: &RustFunctionAbi) -> bool {
        self.0
            .iter()
            .map(|(_, ty)| ty.slot)
            .eq(call.params.iter().copied())
            && result.map(|ty| ty.slot) == call.result
    }

    /// What codegen passes for these parameters. Argument positions of the
    /// consumed and exclusive handles include the receiver.
    pub(crate) fn signature(
        &self,
        result: Option<&CType>,
        execution: ExecutionMode,
        receiver: Option<Receiver>,
        params: &[ExportedParamSummary],
    ) -> RustFunctionAbi {
        let mut call = RustFunctionAbi {
            execution,
            params: self.0.iter().map(|(_, ty)| ty.slot).collect(),
            result: result.map(|ty| ty.slot),
            ..Default::default()
        };
        match receiver {
            Some(Receiver::Consumed) => call.consumed.push(0),
            Some(Receiver::BorrowedMut) => call.exclusive.push(0),
            _ => {}
        }
        let base = usize::from(receiver.is_some());
        for (index, param) in params.iter().enumerate() {
            match param.ownership {
                Param::ConsumedHandle => call.consumed.push(base + index),
                Param::BorrowedHandleMut => call.exclusive.push(base + index),
                _ => {}
            }
        }
        call
    }
}
