//! Generated functions that the runtime calls through a descriptor: what to
//! do with every reference in a value, `Drop` hooks and the thunks behind an
//! existential.

use cranelift_codegen::ir::{InstBuilder, types};
use cranelift_module::{FuncId as ClifFuncId, Linkage, Module};
use finch_abi::collections::ElemRetainFn;
use finch_abi::{
    CallStatus, DestroyFieldsFn, DropHookFn, MUTEX_VALUE_OFFSET, OUTCOME_FLAG_PAYLOAD_INITIALIZED,
    OUTCOME_FLAGS_OFFSET, OUTCOME_HEADER_SIZE, OUTCOME_STATUS_OFFSET, PromoteChildrenFn,
    VisitCallbackFn, VisitStrongFn, symbols,
};
use finch_mir::{FuncId, MirType};

use super::Emitter;
use crate::abi::{FuncAbi, FuncAbiMode, OUTCOME_ALIGN};
use crate::error::CodegenError;
use crate::layout::{FieldLayout, PTR_CLIF_TYPE, StorageRepr};
use crate::lower::callback;
use crate::lower::emit::{
    RELEASE, alloc_temp_slot, build_local, build_passage, call, emit_memcpy, field_addr,
    import_runtime, init_outcome, signature, store, store_const, word_slot,
};
use crate::lower::func::LoweredValue;
use crate::lower::walk::{emit_walk_arc_value, walk_fields};

/// What a generated function does with every reference in a value.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Action {
    Retain,
    /// Also ends weak references. The object may own a native lock.
    Release {
        mutex: bool,
    },
    /// Hand each reference to a callback with its context.
    Visit,
    /// Count owners atomically from now on.
    Promote,
}

impl Emitter<'_, '_, '_> {
    /// `(value)` or, to visit, `(value, callback, context)`.
    pub(super) fn walk(
        &mut self,
        symbol: &str,
        fields: &[FieldLayout],
        action: Action,
    ) -> Result<ClifFuncId, CodegenError> {
        let [acyclic, cyclic] = match action {
            Action::Retain => [symbols::RT_RC_INC; 2],
            Action::Release { .. } => RELEASE,
            // Visiting calls no runtime function.
            Action::Promote | Action::Visit => [symbols::RT_MAKE_SHARED; 2],
        };
        let (acyclic, cyclic) = (
            import_runtime(self.module, self.conv, acyclic)?,
            import_runtime(self.module, self.conv, cyclic)?,
        );
        let end_weak = import_runtime(self.module, self.conv, symbols::RT_WEAK_DESTROY)?;
        let end_mutex = import_runtime(self.module, self.conv, symbols::RT_MUTEX_DESTROY)?;
        // The table of an element has the same types as a descriptor here.
        let sig = match action {
            Action::Retain => callback::signature::<ElemRetainFn>(self.conv),
            Action::Release { .. } => callback::signature::<DestroyFieldsFn>(self.conv),
            Action::Visit => callback::signature::<VisitStrongFn>(self.conv),
            Action::Promote => callback::signature::<PromoteChildrenFn>(self.conv),
        };
        let visitor = callback::signature::<VisitCallbackFn>(self.conv);
        let (mir, layouts) = (self.mir, &mut *self.layouts);
        build_local(
            self.module,
            symbol,
            sig,
            self.output,
            |module, fb, params| {
                let base = params[0];
                if action == (Action::Release { mutex: true }) {
                    // The lock is in front of the value. The last claim on the object
                    // goes away after users, parked waiters and cleanup actions have
                    // all finished.
                    let object = fb.ins().iadd_imm_s(base, -(MUTEX_VALUE_OFFSET as i64));
                    call(module, fb, end_mutex, &[object]);
                }
                let callback = (action == Action::Visit).then(|| fb.import_signature(visitor));
                for field in fields {
                    if field.is_weak && matches!(action, Action::Release { .. }) {
                        let addr = field_addr(fb, base, field.offset);
                        call(module, fb, end_weak, &[addr]);
                    }
                    let field = std::slice::from_ref(field);
                    walk_fields(fb, mir, layouts, base, field, &mut |fb, value, cycle| {
                        let Some(sig) = callback else {
                            call(module, fb, if cycle { cyclic } else { acyclic }, &[value]);
                            return;
                        };
                        let (visit, next) = (fb.create_block(), fb.create_block());
                        fb.ins().brif(value, visit, &[], next, &[]);
                        fb.switch_to_block(visit);
                        fb.ins().call_indirect(sig, params[1], &[value, params[2]]);
                        fb.ins().jump(next, &[]);
                        fb.switch_to_block(next);
                    });
                }
                fb.ins().return_(&[]);
                Ok(())
            },
        )
    }

    /// `(payload)` calls the class's compiled `Drop.drop(self)`.
    pub(super) fn drop_hook(
        &mut self,
        symbol: &str,
        payload_offset: usize,
        function: ClifFuncId,
        abi: &FuncAbi,
    ) -> Result<ClifFuncId, CodegenError> {
        let sig = callback::signature::<DropHookFn>(self.conv);
        build_local(
            self.module,
            symbol,
            sig,
            self.output,
            |module, fb, params| {
                let object = fb.ins().iadd_imm_s(params[0], -(payload_offset as i64));
                // `rt_rc_dec` sets `ObjHeader.count = 0` (`Dead`) and invalidates weaks before
                // invoking `drop_hook`. Direct `RcDec(self)` on param 0 is elided in `lower/stmt.rs`
                // via `FuncLowering::is_drop_fn`, but `drop_fn` may still retain/release `self`
                // through aliases or helpers. Temporarily set `count = 2` so any such release
                // stays non-zero without triggering recursive destruction or a dead-object trap,
                // then restore `0` (`Dead`) before returning to `rt_rc_dec` for `destroy_fields`
                // + deallocation.
                store_const(fb, types::I64, 2, object, 0);
                match abi.mode {
                    FuncAbiMode::Direct => call(module, fb, function, &[object]),
                    FuncAbiMode::ThreeExit => {
                        let size = abi.outcome_total_size.max(OUTCOME_HEADER_SIZE);
                        let (_, outcome) = alloc_temp_slot(fb, size, OUTCOME_ALIGN);
                        init_outcome(fb, outcome, abi.outcome_payload_size);
                        call(module, fb, function, &[outcome, object])
                    }
                };
                store_const(fb, types::I64, 0, object, 0);
                fb.ins().return_(&[]);
                Ok(())
            },
        )
    }

    /// `(outcome, object, arguments...) -> status` for one method behind an
    /// existential. The thunk takes the receiver of type `concrete` out of
    /// the object. If the method consumes it, the object keeps its own owner.
    pub(super) fn witness_thunk(
        &mut self,
        symbol: &str,
        concrete: &MirType,
        id: FuncId,
        function: ClifFuncId,
    ) -> Result<ClifFuncId, CodegenError> {
        let mir = self.mir;
        let Some(method) = mir.function(id) else {
            return Err(super::invalid(format!(
                "unknown witness method function {id}"
            )));
        };
        let abi = &self.func_abis[&id];
        let retain = import_runtime(self.module, self.conv, symbols::RT_RC_INC)?;
        let mut types = method
            .params
            .iter()
            .map(|param| &method.locals[param.index()].ty);
        let receiver = types.next();
        let consumes = method
            .params
            .first()
            .is_some_and(|&p| !method.is_borrowed(p));
        let mut params = vec![PTR_CLIF_TYPE; 2];
        for ty in types {
            params.extend(self.layouts.type_layout(mir, ty).parameter());
        }
        let result = self.layouts.type_layout(mir, &method.return_ty);
        let sig = signature(self.conv, &params, &[types::I8]);
        let layouts = &mut *self.layouts;
        let id = self.module.declare_function(symbol, Linkage::Local, &sig)?;
        build_passage(
            self.module,
            id,
            symbol,
            sig,
            self.output,
            |module, fb, params| {
                let (outcome, object) = (params[0], params[1]);
                let payload = fb.ins().iadd_imm_s(outcome, OUTCOME_HEADER_SIZE as i64);
                let mut args = Vec::with_capacity(params.len());
                match abi.mode {
                    FuncAbiMode::ThreeExit => args.push(outcome),
                    FuncAbiMode::Direct => args.extend(abi.has_sret.then_some(payload)),
                }
                if matches!(concrete, MirType::Class(_)) {
                    if consumes {
                        call(module, fb, retain, &[object]);
                    }
                    args.push(object);
                } else if let Some(ty) = receiver {
                    let offset = layouts.boxed_value_layout(mir, concrete).payload_offset;
                    let addr = fb.ins().iadd_imm_s(object, offset as i64);
                    if consumes {
                        emit_walk_arc_value(fb, mir, layouts, addr, ty, &mut |fb, value, _| {
                            call(module, fb, retain, &[value]);
                        });
                    }
                    let layout = layouts.type_layout(mir, ty);
                    if let StorageRepr::Memory { size, align } = layout.repr {
                        let copy = word_slot(fb, &layout);
                        emit_memcpy(fb, copy, addr, size, align);
                        args.push(copy);
                    } else {
                        args.extend(LoweredValue::at(fb, addr, &layout).word());
                    }
                }
                args.extend(&params[2..]);
                let inst = call(module, fb, function, &args);
                let returned = fb.inst_results(inst).first().copied();
                let status = match (abi.mode, returned) {
                    (FuncAbiMode::ThreeExit, Some(status)) => status,
                    (_, returned) => {
                        if let Some(value) = returned {
                            store(fb, value, payload, 0);
                        }
                        let status = i64::from(CallStatus::Ok.as_u8());
                        let status = fb.ins().iconst(types::I8, status);
                        store(fb, status, outcome, OUTCOME_STATUS_OFFSET);
                        let flags = if result.is_zero_sized() {
                            0
                        } else {
                            OUTCOME_FLAG_PAYLOAD_INITIALIZED
                        };
                        let flags = i64::from(flags);
                        store_const(fb, types::I8, flags, outcome, OUTCOME_FLAGS_OFFSET);
                        status
                    }
                };
                fb.ins().return_(&[status]);
                Ok(())
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use finch_abi::SupportedTarget;
    use finch_abi::collections::{ElemReleaseFn, ElemVisitFn};

    use super::*;
    use crate::isa::default_call_conv;

    /// `walk` writes one function for an element and for the fields of an
    /// object, so the runtime has to call both in the same way.
    #[test]
    fn an_element_and_an_object_have_the_same_hooks() {
        for target in SupportedTarget::ALL {
            let conv = default_call_conv(target);
            assert_eq!(
                callback::signature::<ElemReleaseFn>(conv),
                callback::signature::<DestroyFieldsFn>(conv)
            );
            assert_eq!(
                callback::signature::<ElemVisitFn>(conv),
                callback::signature::<VisitStrongFn>(conv)
            );
        }
    }
}
