//! Generated functions that the runtime calls through a descriptor: what to
//! do with every reference in a value, `Drop` hooks and the thunks behind an
//! existential.

use cranelift_codegen::ir::{InstBuilder, Value, condcodes::IntCC, types};
use cranelift_frontend::{FunctionBuilder, Switch};
use cranelift_module::{FuncId as ClifFuncId, Linkage, Module};
use finch_abi::{
    CallStatus, MUTEX_VALUE_OFFSET, OUTCOME_FLAG_PAYLOAD_INITIALIZED, OUTCOME_FLAGS_OFFSET,
    OUTCOME_HEADER_SIZE, OUTCOME_STATUS_OFFSET, symbols,
};
use finch_mir::{FuncId, MirModule, MirType};

use super::Emitter;
use crate::abi::{FuncAbi, FuncAbiMode, OUTCOME_ALIGN, init_outcome};
use crate::error::CodegenError;
use crate::layout::{CLOSURE_ENV_OFFSET, FieldLayout, LayoutCache, PTR_CLIF_TYPE, StorageRepr};
use crate::lower::emit::{
    RELEASE, build_local, build_passage, call, field_addr, import_runtime, load, load_ptr,
    signature, store, store_const,
};
use crate::lower::func::{FuncLowering, LoweredValue, emit_memcpy};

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
        let params = if action == Action::Visit { 3 } else { 1 };
        let sig = signature(self.conv, &vec![PTR_CLIF_TYPE; params], &[]);
        let callback = signature(self.conv, &[PTR_CLIF_TYPE; 2], &[]);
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
                let callback = (action == Action::Visit).then(|| fb.import_signature(callback));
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
        let sig = signature(self.conv, &[PTR_CLIF_TYPE], &[]);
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
                        let (_, outcome) = FuncLowering::alloc_temp_slot(fb, size, OUTCOME_ALIGN);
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
                        let copy = FuncLowering::word_slot(fb, &layout);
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

/// Recursively walks all owned ARC heap handles inside a value located at `base_addr`
/// of type `ty`, invoking `on_handle(fb, handle_ptr_value, is_cyclic)` on each handle.
pub fn emit_walk_arc_value<F>(
    fb: &mut FunctionBuilder<'_>,
    mir_module: &MirModule,
    layouts: &mut LayoutCache,
    base_addr: Value,
    ty: &MirType,
    on_handle: &mut F,
) where
    F: FnMut(&mut FunctionBuilder<'_>, Value, bool),
{
    match ty {
        MirType::Void
        | MirType::Bool
        | MirType::Int { .. }
        | MirType::Float64
        | MirType::FnPtr { .. }
        | MirType::RawPtr => {}

        MirType::String
        | MirType::Array(_)
        | MirType::Dict(_, _)
        | MirType::Set(_)
        | MirType::Stream(_)
        | MirType::Class(_)
        | MirType::OpaqueHandle(_) => {
            if ty.needs_arc(mir_module) {
                let handle = load_ptr(fb, base_addr, 0);
                let cyclic = ty.reaches_cycle(mir_module);
                on_handle(fb, handle, cyclic);
            }
        }

        // Only the environment of a closure is an ARC handle.
        MirType::Closure { .. } => {
            let env_ptr = load_ptr(fb, base_addr, CLOSURE_ENV_OFFSET);
            on_handle(fb, env_ptr, true);
        }

        // Existential: `{ payload @ 0, witness @ 8 }`. `payload` is an ARC handle.
        MirType::Existential { .. } => {
            let payload_ptr = load_ptr(fb, base_addr, 0);
            on_handle(fb, payload_ptr, true);
        }

        MirType::Tuple(elems) => {
            let fields = layouts.tuple_layout(mir_module, elems).fields;
            walk_fields(fb, mir_module, layouts, base_addr, &fields, on_handle);
        }

        MirType::Struct(sid) => {
            let fields = layouts.struct_layout(mir_module, *sid).fields.clone();
            walk_fields(fb, mir_module, layouts, base_addr, &fields, on_handle);
        }

        MirType::Enum(eid) => {
            let el = layouts.enum_layout(mir_module, *eid).clone();
            if !el.has_tag {
                return;
            }
            let arc_variants: Vec<_> = el
                .variants
                .iter()
                .filter(|v| v.fields.iter().any(|f| f.ty.needs_arc(mir_module)))
                .cloned()
                .collect();
            if arc_variants.is_empty() {
                return;
            }
            let tag = load(fb, types::I32, base_addr, 0);
            let done_bb = fb.create_block();
            if arc_variants.len() > 2 {
                let mut switch = Switch::new();
                let arms: Vec<_> = arc_variants
                    .into_iter()
                    .map(|v| {
                        let bb = fb.create_block();
                        switch.set_entry(u128::from(v.tag), bb);
                        (bb, v.fields)
                    })
                    .collect();
                switch.emit(fb, tag, done_bb);
                for (bb, fields) in arms {
                    fb.switch_to_block(bb);
                    walk_fields(fb, mir_module, layouts, base_addr, &fields, on_handle);
                    fb.ins().jump(done_bb, &[]);
                }
            } else {
                for v in arc_variants {
                    let is_tag = fb.ins().icmp_imm_s(IntCC::Equal, tag, v.tag as i64);
                    let match_bb = fb.create_block();
                    let next_bb = fb.create_block();
                    fb.ins().brif(is_tag, match_bb, &[], next_bb, &[]);

                    fb.switch_to_block(match_bb);
                    walk_fields(fb, mir_module, layouts, base_addr, &v.fields, on_handle);
                    fb.ins().jump(done_bb, &[]);

                    fb.switch_to_block(next_bb);
                }
                fb.ins().jump(done_bb, &[]);
            }
            fb.switch_to_block(done_bb);
        }
    }
}

/// Walks the owned references in the fields of a value. A weak field owns
/// none.
fn walk_fields<F>(
    fb: &mut FunctionBuilder<'_>,
    mir_module: &MirModule,
    layouts: &mut LayoutCache,
    base: Value,
    fields: &[FieldLayout],
    on_handle: &mut F,
) where
    F: FnMut(&mut FunctionBuilder<'_>, Value, bool),
{
    for field in fields {
        if !field.is_weak && field.ty.needs_arc(mir_module) {
            let addr = field_addr(fb, base, field.offset);
            emit_walk_arc_value(fb, mir_module, layouts, addr, &field.ty, on_handle);
        }
    }
}
