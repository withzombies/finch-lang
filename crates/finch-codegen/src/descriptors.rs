//! Static runtime descriptor emission: 8-byte-aligned `finch_abi::TypeDesc`,
//! `finch_abi::WitnessTable`, array `ElemOps`, and generated `extern "C"`
//! `destroy_fields`, `visit_strong`, `promote_children`, and `drop_hook` helpers.

use core::mem::{align_of, offset_of, size_of};
use std::collections::{HashMap, HashSet};

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    AbiParam, InstBuilder, MemFlagsData, Signature, StackSlotData, StackSlotKind, Value, types,
};
use cranelift_codegen::isa::CallConv;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{DataDescription, DataId, FuncId as ClifFuncId, Linkage, Module};
use cranelift_object::ObjectModule;
use finch_abi::collections::{DictOps, ElemOps, SetOps};
use finch_abi::{
    CallStatus, OUTCOME_FLAG_PAYLOAD_INITIALIZED, OUTCOME_FLAGS_OFFSET, OUTCOME_HEADER_SIZE,
    OUTCOME_STATUS_OFFSET, SupportedTarget, TypeDesc, TypeFlags, WitnessTable, symbols,
};
use finch_mir::{
    AggregateKind, ClassId, FuncId, MirModule, MirType, Rvalue, StatementKind, WitnessTableId,
};

use crate::abi::{FuncAbi, FuncAbiMode, known_runtime_signature};
use crate::error::CodegenError;
use crate::isa::default_call_conv;
use crate::layout::{
    ClassLayout, FieldLayout, LayoutCache, PTR_CLIF_TYPE, PTR_SIZE, StorageRepr, TypeLayout,
};
use crate::lower::emit::{ClifOutput, define_checked};
use crate::lower::func::emit_memcpy;

// Compile-time assertions locking our byte-serialization offsets to `finch_abi`.
const _: () = {
    assert!(size_of::<TypeDesc>() == 72);
    assert!(align_of::<TypeDesc>() >= 8);
    assert!(offset_of!(TypeDesc, type_id) == 0);
    assert!(offset_of!(TypeDesc, size) == 8);
    assert!(offset_of!(TypeDesc, align) == 16);
    assert!(offset_of!(TypeDesc, payload_offset) == 24);
    assert!(offset_of!(TypeDesc, flags) == 32);
    assert!(offset_of!(TypeDesc, drop_hook) == 40);
    assert!(offset_of!(TypeDesc, destroy_fields) == 48);
    assert!(offset_of!(TypeDesc, visit_strong) == 56);
    assert!(offset_of!(TypeDesc, promote_children) == 64);

    assert!(size_of::<WitnessTable>() == 32);
    assert!(offset_of!(WitnessTable, type_desc) == 0);
    assert!(offset_of!(WitnessTable, trait_id) == 8);
    assert!(offset_of!(WitnessTable, method_count) == 16);
    assert!(offset_of!(WitnessTable, methods) == 24);
};

/// Byte offset of `WitnessTable::method_count`.
pub const WITNESS_METHOD_COUNT_OFFSET: i32 = offset_of!(WitnessTable, method_count) as i32;

/// Byte offset of `WitnessTable::methods` (pointer to static method array).
pub const WITNESS_METHODS_OFFSET: i32 = offset_of!(WitnessTable, methods) as i32;

/// Static runtime descriptor table emitted into an [`ObjectModule`].
#[derive(Debug, Default)]
pub struct DescriptorTable {
    /// `TypeDesc` data symbol for each `ClassId`.
    pub class_descs: HashMap<ClassId, DataId>,
    /// `WitnessTable` data symbol for each `WitnessTableId`.
    pub witness_tables: HashMap<WitnessTableId, DataId>,
    /// Boxed concrete-value `TypeDesc` data symbol for each `WitnessTableId`
    /// (used by `Rvalue::BoxExistential`).
    pub witness_box_descs: HashMap<WitnessTableId, DataId>,
    /// Closure environment `TypeDesc` data symbol keyed by capture types.
    pub closure_env_descs: HashMap<Vec<MirType>, DataId>,
    /// Static `ElemOps` data symbol keyed by array element type.
    pub array_elem_ops: HashMap<MirType, DataId>,
    /// Static `DictOps` data symbol keyed by `(key_ty, val_ty)`.
    pub dict_ops: HashMap<(MirType, MirType), DataId>,
    /// Static `SetOps` data symbol keyed by element `key_ty`.
    pub set_ops: HashMap<MirType, DataId>,
    /// Generated helper CLIF dumps (`(symbol, ir_text)`).
    pub clif_dumps: Vec<(String, String)>,
}

/// Runtime helper imports required by generated descriptor hooks.
#[derive(Debug, Clone, Copy)]
struct DescriptorRuntimeImports {
    rc_dec_acyclic: ClifFuncId,
    rc_dec_cyclic: ClifFuncId,
    rc_inc: ClifFuncId,
    weak_destroy: ClifFuncId,
    mutex_free: ClifFuncId,
    make_shared: ClifFuncId,
}

impl DescriptorTable {
    /// Emits all `TypeDesc`s, `WitnessTable`s, closure environment descriptors,
    /// array `ElemOps`, and their generated `extern "C"` hook functions into `object_module`.
    pub fn emit_all(
        object_module: &mut ObjectModule,
        mir_module: &MirModule,
        layouts: &mut LayoutCache,
        func_ids: &HashMap<FuncId, ClifFuncId>,
        func_abis: &HashMap<FuncId, FuncAbi>,
        target: SupportedTarget,
    ) -> Result<Self, CodegenError> {
        let mut dumps = Vec::new();
        let mut table = Self::emit(
            object_module,
            mir_module,
            layouts,
            func_ids,
            func_abis,
            target,
            &mut ClifOutput::Named(&mut dumps),
        )?;
        table.clif_dumps = dumps;
        Ok(table)
    }

    pub(crate) fn emit(
        object_module: &mut ObjectModule,
        mir_module: &MirModule,
        layouts: &mut LayoutCache,
        func_ids: &HashMap<FuncId, ClifFuncId>,
        func_abis: &HashMap<FuncId, FuncAbi>,
        target: SupportedTarget,
        output: &mut ClifOutput<'_>,
    ) -> Result<Self, CodegenError> {
        let call_conv = default_call_conv(target);
        let mut table = Self::default();
        let mut rt_imports: Option<DescriptorRuntimeImports> = None;

        // 1. Emit a `TypeDesc` + hooks for every `ClassDef` in `mir_module`.
        // AllocClosure descriptors are keyed by capture shape, unlike
        // the synthetic environment classes in the storage graph.
        let mut cyclic_environments = HashSet::new();
        for class_def in &mir_module.classes {
            if class_def.kind == finch_mir::ClassKind::ClosureEnv && class_def.can_cycle {
                cyclic_environments.insert(
                    class_def
                        .fields
                        .iter()
                        .map(|f| f.ty.clone())
                        .collect::<Vec<_>>(),
                );
            }
            let class_layout = layouts.class_layout(mir_module, class_def.id).clone();
            let sym_base = format!(
                "__finch_class_{}_{}",
                class_def.id.raw(),
                sanitize_symbol(&class_def.name)
            );
            let type_id = stable_type_id(&sym_base);
            let flags = class_def.type_flags();

            let drop_hook_id = if class_def.has_drop {
                if let Some(drop_fid) = class_def.drop_fn {
                    let drop_clif_id =
                        *func_ids
                            .get(&drop_fid)
                            .ok_or_else(|| CodegenError::InvalidMir {
                                function: "<descriptors>".to_owned(),
                                message: format!(
                                    "class `{}` references unknown drop_fn {drop_fid}",
                                    class_def.name
                                ),
                                span: class_def.span,
                            })?;
                    let drop_abi =
                        func_abis
                            .get(&drop_fid)
                            .ok_or_else(|| CodegenError::InvalidMir {
                                function: "<descriptors>".to_owned(),
                                message: format!("missing ABI for drop_fn {drop_fid}"),
                                span: class_def.span,
                            })?;
                    let thunk_sym = format!("{sym_base}__drop_hook");
                    let thunk_id = emit_drop_hook_thunk(
                        object_module,
                        call_conv,
                        &thunk_sym,
                        class_layout.payload_offset,
                        drop_clif_id,
                        drop_abi,
                        output,
                    )?;
                    Some(thunk_id)
                } else {
                    None
                }
            } else {
                None
            };

            let desc_id = emit_type_desc_for_layout(
                object_module,
                mir_module,
                layouts,
                call_conv,
                &sym_base,
                type_id,
                &class_layout,
                flags,
                drop_hook_id,
                matches!(class_def.kind, finch_mir::ClassKind::MutexStorage),
                &mut rt_imports,
                output,
            )?;
            table.class_descs.insert(class_def.id, desc_id);
        }

        // 2. Scan for all `AllocClosure` capture shapes and emit env `TypeDesc`s.
        let mut closure_shapes: Vec<Vec<MirType>> = Vec::new();
        for func in &mir_module.functions {
            for block in &func.blocks {
                for stmt in &block.statements {
                    if let StatementKind::Assign {
                        value: Rvalue::AllocClosure { captures, .. },
                        ..
                    } = &stmt.kind
                        && !captures.is_empty()
                    {
                        let mut cap_tys = Vec::with_capacity(captures.len());
                        for op in captures {
                            let ty = match op {
                                finch_mir::Operand::Const(c) => c.ty(),
                                finch_mir::Operand::Copy(p) | finch_mir::Operand::Move(p) => {
                                    mir_module.place_ty(func, p).unwrap_or(MirType::RawPtr)
                                }
                            };
                            cap_tys.push(ty);
                        }
                        if !closure_shapes.contains(&cap_tys) {
                            closure_shapes.push(cap_tys);
                        }
                    }
                }
            }
        }
        for (idx, cap_tys) in closure_shapes.into_iter().enumerate() {
            let env_layout = layouts.closure_env_layout(mir_module, &cap_tys);
            let sym_base = format!("__finch_closure_env_{idx}");
            let type_id = stable_type_id(&sym_base);
            let mut flags = TypeFlags::empty();
            if cap_tys.iter().all(|t| t.is_send(mir_module)) {
                flags |= TypeFlags::SHAREABLE;
            }
            // The environment may itself hold the last external alias.
            if cyclic_environments.contains(&cap_tys) {
                flags |= TypeFlags::CAN_CYCLE;
            }
            if cap_tys.iter().any(|t| t.reaches_cycle(mir_module)) {
                flags |= TypeFlags::REACHES_CYCLE;
            }
            let desc_id = emit_type_desc_for_layout(
                object_module,
                mir_module,
                layouts,
                call_conv,
                &sym_base,
                type_id,
                &env_layout,
                flags,
                None,
                false,
                &mut rt_imports,
                output,
            )?;
            table.closure_env_descs.insert(cap_tys, desc_id);
        }

        // 3. Emit `WitnessTable` + method array + boxed concrete-type `TypeDesc` for every `WitnessTableDef`.
        for wt in &mir_module.witness_tables {
            // Choose or emit the `TypeDesc` for the boxed concrete type.
            let box_desc_id = match &wt.concrete_ty {
                MirType::Class(cid) => {
                    if let Some(&existing) = table.class_descs.get(cid) {
                        existing
                    } else {
                        let box_layout = layouts.boxed_value_layout(mir_module, &wt.concrete_ty);
                        let sym_base = format!("__finch_wt_box_{}", wt.id.raw());
                        emit_type_desc_for_layout(
                            object_module,
                            mir_module,
                            layouts,
                            call_conv,
                            &sym_base,
                            stable_type_id(&sym_base),
                            &box_layout,
                            wt.type_flags,
                            None,
                            false,
                            &mut rt_imports,
                            output,
                        )?
                    }
                }
                _ => {
                    let box_layout = layouts.boxed_value_layout(mir_module, &wt.concrete_ty);
                    let sym_base = format!(
                        "__finch_wt_box_{}_{}",
                        wt.id.raw(),
                        sanitize_symbol(&wt.name)
                    );
                    emit_type_desc_for_layout(
                        object_module,
                        mir_module,
                        layouts,
                        call_conv,
                        &sym_base,
                        stable_type_id(&sym_base),
                        &box_layout,
                        wt.type_flags,
                        None,
                        false,
                        &mut rt_imports,
                        output,
                    )?
                }
            };
            table.witness_box_descs.insert(wt.id, box_desc_id);

            // Emit static read-only method pointer array.
            // Slots `0..N` store raw monomorphized method pointers (used by direct
            // raw witness calls), and slots `N..2*N` store uniform `ThreeExit`
            // existential-unboxing thunks `(outcome_ptr, payload_obj_ptr, args...) -> u8`
            // dispatched dynamically through `ExistentialBox.witness`.
            let methods_sym = format!(
                "__finch_wt_methods_{}_{}",
                wt.id.raw(),
                sanitize_symbol(&wt.name)
            );
            let methods_data_id = object_module
                .declare_data(&methods_sym, Linkage::Local, false, false)
                .map_err(|e| CodegenError::Module(e.to_string()))?;

            let n_methods = wt.methods.len();
            let mut thunk_ids = Vec::with_capacity(n_methods);
            for (slot, &method_fid) in wt.methods.iter().enumerate() {
                let clif_fid = *func_ids.get(&method_fid).ok_or_else(|| {
                    CodegenError::InvalidMir {
                        function: "<descriptors>".to_owned(),
                        message: format!(
                            "witness table `{}` slot {slot} references unknown function {method_fid}",
                            wt.name
                        ),
                        span: finch_diagnostics::Span::DUMMY,
                    }
                })?;
                let method_abi = &func_abis[&method_fid];
                let imports = ensure_rt_imports(object_module, call_conv, &mut rt_imports)?;
                let thunk_sym = format!(
                    "__finch_wt_thunk_{}_{}_s{slot}",
                    wt.id.raw(),
                    sanitize_symbol(&wt.name)
                );
                let thunk_id = emit_witness_method_thunk(
                    object_module,
                    mir_module,
                    layouts,
                    call_conv,
                    &thunk_sym,
                    &wt.concrete_ty,
                    method_fid,
                    clif_fid,
                    method_abi,
                    imports,
                    output,
                )?;
                thunk_ids.push((clif_fid, thunk_id));
            }

            let mut methods_desc = DataDescription::new();
            methods_desc.set_align(8);
            let array_bytes = (n_methods.saturating_mul(2).max(1)) * PTR_SIZE;
            // Must use `define` (not `define_zeroinit`) because relocations are illegal
            // in Mach-O `S_ZEROFILL` (`__bss`) sections!
            methods_desc.define(vec![0u8; array_bytes].into_boxed_slice());
            for (slot, &(clif_fid, thunk_id)) in thunk_ids.iter().enumerate() {
                let func_ref = object_module.declare_func_in_data(clif_fid, &mut methods_desc);
                methods_desc.write_function_addr((slot * PTR_SIZE) as u32, func_ref);

                let thunk_ref = object_module.declare_func_in_data(thunk_id, &mut methods_desc);
                methods_desc.write_function_addr(((n_methods + slot) * PTR_SIZE) as u32, thunk_ref);
            }
            object_module
                .define_data(methods_data_id, &methods_desc)
                .map_err(|e| CodegenError::Module(e.to_string()))?;

            // Emit static read-only `WitnessTable` struct (32 bytes, 8-byte aligned).
            let wt_sym = format!("__finch_wt_{}_{}", wt.id.raw(), sanitize_symbol(&wt.name));
            let wt_data_id = object_module
                .declare_data(&wt_sym, Linkage::Local, false, false)
                .map_err(|e| CodegenError::Module(e.to_string()))?;

            let mut wt_bytes = vec![0u8; size_of::<WitnessTable>()];
            // The ABI records the leading protocol. Marker-only boxes have no slots.
            let leading_trait = wt.traits.first().map_or(0, |id| u64::from(id.raw()));
            wt_bytes[8..16].copy_from_slice(&leading_trait.to_le_bytes());
            wt_bytes[16..24].copy_from_slice(&(wt.methods.len() as u64).to_le_bytes());

            let mut wt_desc = DataDescription::new();
            wt_desc.set_align(8);
            wt_desc.define(wt_bytes.into_boxed_slice());

            let type_desc_gv = object_module.declare_data_in_data(box_desc_id, &mut wt_desc);
            wt_desc.write_data_addr(0, type_desc_gv, 0);

            let methods_gv = object_module.declare_data_in_data(methods_data_id, &mut wt_desc);
            wt_desc.write_data_addr(24, methods_gv, 0);

            object_module
                .define_data(wt_data_id, &wt_desc)
                .map_err(|e| CodegenError::Module(e.to_string()))?;

            table.witness_tables.insert(wt.id, wt_data_id);
        }

        // 4. Scan ALL types across the module for `Array<T>`, `Dict<K, V>`, and `Set<T>`
        //    and emit static `ElemOps`, `DictOps`, and `SetOps` descriptors.
        let mut array_elem_tys: Vec<MirType> = Vec::new();
        let mut dict_kv_tys: Vec<(MirType, MirType)> = Vec::new();
        let mut set_elem_tys: Vec<MirType> = Vec::new();

        fn collect_collection_types(
            ty: &MirType,
            arrays: &mut Vec<MirType>,
            dicts: &mut Vec<(MirType, MirType)>,
            sets: &mut Vec<MirType>,
        ) {
            match ty {
                MirType::Array(elem) => {
                    if !arrays.contains(elem) {
                        arrays.push((**elem).clone());
                    }
                    collect_collection_types(elem, arrays, dicts, sets);
                }
                MirType::Dict(k, v) => {
                    let pair = ((**k).clone(), (**v).clone());
                    if !dicts.contains(&pair) {
                        dicts.push(pair);
                    }
                    collect_collection_types(k, arrays, dicts, sets);
                    collect_collection_types(v, arrays, dicts, sets);
                }
                MirType::Set(k) => {
                    if !sets.contains(k) {
                        sets.push((**k).clone());
                    }
                    collect_collection_types(k, arrays, dicts, sets);
                }
                MirType::Stream(elem) => {
                    if !arrays.contains(elem) {
                        arrays.push((**elem).clone());
                    }
                    collect_collection_types(elem, arrays, dicts, sets);
                }
                MirType::Tuple(elems) => {
                    for e in elems {
                        collect_collection_types(e, arrays, dicts, sets);
                    }
                }
                MirType::Closure { params, ret, .. } | MirType::FnPtr { params, ret } => {
                    if let MirType::Closure {
                        abi: finch_mir::ClosureAbi::Outcome(Some(error)),
                        ..
                    } = ty
                    {
                        collect_collection_types(error, arrays, dicts, sets);
                    }
                    for p in params {
                        collect_collection_types(p, arrays, dicts, sets);
                    }
                    collect_collection_types(ret, arrays, dicts, sets);
                }
                _ => {}
            }
        }

        for s in &mir_module.structs {
            for f in &s.fields {
                collect_collection_types(
                    &f.ty,
                    &mut array_elem_tys,
                    &mut dict_kv_tys,
                    &mut set_elem_tys,
                );
            }
        }
        for c in &mir_module.classes {
            for f in &c.fields {
                collect_collection_types(
                    &f.ty,
                    &mut array_elem_tys,
                    &mut dict_kv_tys,
                    &mut set_elem_tys,
                );
            }
        }
        for e in &mir_module.enums {
            for v in &e.variants {
                for p in &v.fields {
                    collect_collection_types(
                        p,
                        &mut array_elem_tys,
                        &mut dict_kv_tys,
                        &mut set_elem_tys,
                    );
                }
            }
        }
        for func in &mir_module.functions {
            collect_collection_types(
                &func.return_ty,
                &mut array_elem_tys,
                &mut dict_kv_tys,
                &mut set_elem_tys,
            );
            for local in &func.locals {
                collect_collection_types(
                    &local.ty,
                    &mut array_elem_tys,
                    &mut dict_kv_tys,
                    &mut set_elem_tys,
                );
            }
            for block in &func.blocks {
                for stmt in &block.statements {
                    if let StatementKind::Assign {
                        value:
                            Rvalue::Aggregate {
                                kind: AggregateKind::Array(elem_ty),
                                ..
                            },
                        ..
                    } = &stmt.kind
                        && !array_elem_tys.contains(elem_ty)
                    {
                        array_elem_tys.push(elem_ty.clone());
                    }
                }
                if let Some(term) = &block.terminator
                    && let finch_mir::TerminatorKind::Call {
                        callee: finch_mir::MirCallee::Runtime(sym),
                        args,
                        dest,
                        ..
                    } = &term.kind
                {
                    let mut push_elem = |ty: &MirType| {
                        if !array_elem_tys.contains(ty) {
                            array_elem_tys.push(ty.clone());
                        }
                    };
                    let mut push_set = |ty: &MirType| {
                        if !set_elem_tys.contains(ty) {
                            set_elem_tys.push(ty.clone());
                        }
                    };
                    let op_ty = |op: &finch_mir::Operand| -> Option<MirType> {
                        match op {
                            finch_mir::Operand::Copy(p) | finch_mir::Operand::Move(p) => {
                                mir_module.place_ty(func, p)
                            }
                            finch_mir::Operand::Const(_) => None,
                        }
                    };
                    match sym.as_str() {
                        symbols::RT_TASK_BIND | symbols::RT_TASK_READ => {
                            if let Some(payload) = args.get(1).and_then(&op_ty) {
                                push_elem(&payload);
                            }
                        }
                        symbols::RT_SERVICE_SERVE | symbols::RT_SERVICE_CALL => {
                            // Every reply crosses a typed slot. A factory also
                            // moves the active result field into its own slot.
                            if let Some(MirType::Closure { ret, .. }) = args.last().and_then(&op_ty)
                            {
                                push_elem(&ret);
                                if sym == symbols::RT_SERVICE_SERVE
                                    && let MirType::Enum(id) = *ret
                                    && let Some(result) = mir_module.enum_def(id)
                                {
                                    for field in
                                        result.variants.iter().flat_map(|case| &case.fields)
                                    {
                                        push_elem(field);
                                    }
                                }
                            }
                        }
                        symbols::RT_STREAM_FROM_PULL => {
                            // Both thunk results cross an erased slot boundary.
                            // The open callback returns C and step returns T?.
                            for arg in args {
                                if let Some(MirType::Closure { ret, .. }) = op_ty(arg) {
                                    push_elem(&ret);
                                }
                            }
                        }
                        symbols::RT_STREAM_FROM_SET => {
                            if let Some(MirType::Set(k)) = args.first().and_then(&op_ty) {
                                push_elem(&k);
                                push_set(&k);
                            }
                        }
                        symbols::RT_ARRAY_PAR_REDUCE
                        | symbols::RT_STREAM_PAR_REDUCE
                        | symbols::RT_TASKS_PAR_RACE => {
                            if let Some(d) = dest
                                && let Some(dt) = mir_module.place_ty(func, d)
                            {
                                push_elem(&dt);
                            }
                        }
                        symbols::RT_STREAM_WORKLIST if args.len() == 5 => {
                            if let Some(MirType::Closure { ret, .. }) = args.get(3).and_then(&op_ty)
                            {
                                push_set(&ret);
                                push_elem(&ret);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        for (idx, elem_ty) in array_elem_tys.into_iter().enumerate() {
            let elem_layout = layouts.type_layout(mir_module, &elem_ty);
            let sym_base = format!("__finch_elem_ops_{idx}");
            let (retain_fn, release_fn, visit_fn) = if elem_ty.needs_arc(mir_module) {
                let imports = ensure_rt_imports(object_module, call_conv, &mut rt_imports)?;
                let ret_id = emit_elem_retain_hook(
                    object_module,
                    mir_module,
                    layouts,
                    call_conv,
                    &format!("{sym_base}__retain"),
                    &elem_ty,
                    imports,
                    output,
                )?;
                let rel_id = emit_elem_release_hook(
                    object_module,
                    mir_module,
                    layouts,
                    call_conv,
                    &format!("{sym_base}__release"),
                    &elem_ty,
                    imports,
                    output,
                )?;
                let vis_id = emit_elem_visit_hook(
                    object_module,
                    mir_module,
                    layouts,
                    call_conv,
                    &format!("{sym_base}__visit"),
                    &elem_ty,
                    output,
                )?;
                (Some(ret_id), Some(rel_id), Some(vis_id))
            } else {
                (None, None, None)
            };

            let ops_data_id = object_module
                .declare_data(&sym_base, Linkage::Local, false, false)
                .map_err(|e| CodegenError::Module(e.to_string()))?;
            let mut ops_bytes = vec![0u8; size_of::<ElemOps>()];
            write_elem_layout(&mut ops_bytes, 0, &elem_layout, &elem_ty, mir_module);

            let mut ops_desc = DataDescription::new();
            ops_desc.set_align(align_of::<ElemOps>() as u64);
            ops_desc.define(ops_bytes.into_boxed_slice());
            write_elem_hooks(
                object_module,
                &mut ops_desc,
                0,
                (retain_fn, release_fn, visit_fn),
            );
            object_module
                .define_data(ops_data_id, &ops_desc)
                .map_err(|e| CodegenError::Module(e.to_string()))?;
            table.array_elem_ops.insert(elem_ty, ops_data_id);
        }

        // Helper closure for resolving static `(hash_fn, eq_fn)` imports for hash table keys.
        let mut hash_eq_cache: HashMap<&'static str, ClifFuncId> = HashMap::new();
        let mut get_key_hash_eq = |om: &mut ObjectModule,
                                   key_ty: &MirType|
         -> Result<(ClifFuncId, ClifFuncId), CodegenError> {
            if let Some(&(hash, eq)) = mir_module.key_callbacks.get(key_ty) {
                // A callback gets addresses of live key slots. Reject any MIR
                // that would pass a value by the wrong convention or width.
                let callback = |id, params: &[cranelift_codegen::ir::Type], result| {
                    let valid = func_abis.get(&id).is_some_and(|abi| {
                        abi.mode == FuncAbiMode::Direct
                            && abi
                                .signature
                                .params
                                .iter()
                                .map(|arg| arg.value_type)
                                .eq(params.iter().copied())
                            && abi.signature.returns.len() == 1
                            && abi.signature.returns[0].value_type == result
                    });
                    func_ids.get(&id).copied().filter(|_| valid).ok_or_else(|| {
                        CodegenError::Module(format!("invalid key callback {id} for {key_ty:?}"))
                    })
                };
                return Ok((
                    callback(hash, &[PTR_CLIF_TYPE, types::I64, types::I64], types::I64)?,
                    callback(eq, &[PTR_CLIF_TYPE, PTR_CLIF_TYPE], types::I8)?,
                ));
            }
            let (hash_sym, eq_sym) = match key_ty {
                MirType::String => ("rt_key_hash_string", "rt_key_eq_string"),
                MirType::Bool | MirType::Int { bits: 8, .. } => ("rt_key_hash_u8", "rt_key_eq_u8"),
                MirType::Int { bits: 32, .. } => ("rt_key_hash_u32", "rt_key_eq_u32"),
                MirType::Int { bits: 64, .. } => ("rt_key_hash_i64", "rt_key_eq_i64"),
                _ => {
                    return Err(CodegenError::Module(format!(
                        "missing collection key callbacks for {key_ty:?}"
                    )));
                }
            };
            let hash_id = if let Some(&id) = hash_eq_cache.get(hash_sym) {
                id
            } else {
                let mut sig = Signature::new(call_conv);
                sig.params.push(AbiParam::new(PTR_CLIF_TYPE));
                sig.params.push(AbiParam::new(types::I64));
                sig.params.push(AbiParam::new(types::I64));
                sig.returns.push(AbiParam::new(types::I64));
                let id = om
                    .declare_function(hash_sym, Linkage::Import, &sig)
                    .map_err(|e| CodegenError::Module(e.to_string()))?;
                hash_eq_cache.insert(hash_sym, id);
                id
            };
            let eq_id = if let Some(&id) = hash_eq_cache.get(eq_sym) {
                id
            } else {
                let mut sig = Signature::new(call_conv);
                sig.params.push(AbiParam::new(PTR_CLIF_TYPE));
                sig.params.push(AbiParam::new(PTR_CLIF_TYPE));
                sig.returns.push(AbiParam::new(types::I8));
                let id = om
                    .declare_function(eq_sym, Linkage::Import, &sig)
                    .map_err(|e| CodegenError::Module(e.to_string()))?;
                hash_eq_cache.insert(eq_sym, id);
                id
            };
            Ok((hash_id, eq_id))
        };

        // 5. Emit static `DictOps` descriptors.
        for (idx, (k_ty, v_ty)) in dict_kv_tys.into_iter().enumerate() {
            let k_layout = layouts.type_layout(mir_module, &k_ty);
            let v_layout = layouts.type_layout(mir_module, &v_ty);
            let sym_base = format!("__finch_dict_ops_{idx}");
            let (k_ret, k_rel, k_vis) = if k_ty.needs_arc(mir_module) {
                let imports = ensure_rt_imports(object_module, call_conv, &mut rt_imports)?;
                (
                    Some(emit_elem_retain_hook(
                        object_module,
                        mir_module,
                        layouts,
                        call_conv,
                        &format!("{sym_base}__kret"),
                        &k_ty,
                        imports,
                        output,
                    )?),
                    Some(emit_elem_release_hook(
                        object_module,
                        mir_module,
                        layouts,
                        call_conv,
                        &format!("{sym_base}__krel"),
                        &k_ty,
                        imports,
                        output,
                    )?),
                    Some(emit_elem_visit_hook(
                        object_module,
                        mir_module,
                        layouts,
                        call_conv,
                        &format!("{sym_base}__kvis"),
                        &k_ty,
                        output,
                    )?),
                )
            } else {
                (None, None, None)
            };
            let (v_ret, v_rel, v_vis) = if v_ty.needs_arc(mir_module) {
                let imports = ensure_rt_imports(object_module, call_conv, &mut rt_imports)?;
                (
                    Some(emit_elem_retain_hook(
                        object_module,
                        mir_module,
                        layouts,
                        call_conv,
                        &format!("{sym_base}__vret"),
                        &v_ty,
                        imports,
                        output,
                    )?),
                    Some(emit_elem_release_hook(
                        object_module,
                        mir_module,
                        layouts,
                        call_conv,
                        &format!("{sym_base}__vrel"),
                        &v_ty,
                        imports,
                        output,
                    )?),
                    Some(emit_elem_visit_hook(
                        object_module,
                        mir_module,
                        layouts,
                        call_conv,
                        &format!("{sym_base}__vvis"),
                        &v_ty,
                        output,
                    )?),
                )
            } else {
                (None, None, None)
            };
            let (hash_fn, eq_fn) = get_key_hash_eq(object_module, &k_ty)?;

            let ops_data_id = object_module
                .declare_data(&sym_base, Linkage::Local, false, false)
                .map_err(|e| CodegenError::Module(e.to_string()))?;
            let mut ops_bytes = vec![0u8; size_of::<DictOps>()];
            let key = offset_of!(DictOps, key);
            write_elem_layout(&mut ops_bytes, key, &k_layout, &k_ty, mir_module);
            let val = offset_of!(DictOps, val);
            write_elem_layout(&mut ops_bytes, val, &v_layout, &v_ty, mir_module);

            let mut ops_desc = DataDescription::new();
            ops_desc.set_align(align_of::<DictOps>() as u64);
            ops_desc.define(ops_bytes.into_boxed_slice());
            write_elem_hooks(object_module, &mut ops_desc, key, (k_ret, k_rel, k_vis));
            write_elem_hooks(object_module, &mut ops_desc, val, (v_ret, v_rel, v_vis));
            for (off, func) in [
                (offset_of!(DictOps, hash), hash_fn),
                (offset_of!(DictOps, eq), eq_fn),
            ] {
                let fref = object_module.declare_func_in_data(func, &mut ops_desc);
                ops_desc.write_function_addr(off as u32, fref);
            }
            object_module
                .define_data(ops_data_id, &ops_desc)
                .map_err(|e| CodegenError::Module(e.to_string()))?;
            table.dict_ops.insert((k_ty, v_ty), ops_data_id);
        }

        // 6. Emit static `SetOps` descriptors.
        for (idx, k_ty) in set_elem_tys.into_iter().enumerate() {
            let k_layout = layouts.type_layout(mir_module, &k_ty);
            let sym_base = format!("__finch_set_ops_{idx}");
            let (k_ret, k_rel, k_vis) = if k_ty.needs_arc(mir_module) {
                let imports = ensure_rt_imports(object_module, call_conv, &mut rt_imports)?;
                (
                    Some(emit_elem_retain_hook(
                        object_module,
                        mir_module,
                        layouts,
                        call_conv,
                        &format!("{sym_base}__kret"),
                        &k_ty,
                        imports,
                        output,
                    )?),
                    Some(emit_elem_release_hook(
                        object_module,
                        mir_module,
                        layouts,
                        call_conv,
                        &format!("{sym_base}__krel"),
                        &k_ty,
                        imports,
                        output,
                    )?),
                    Some(emit_elem_visit_hook(
                        object_module,
                        mir_module,
                        layouts,
                        call_conv,
                        &format!("{sym_base}__kvis"),
                        &k_ty,
                        output,
                    )?),
                )
            } else {
                (None, None, None)
            };
            let (hash_fn, eq_fn) = get_key_hash_eq(object_module, &k_ty)?;

            let ops_data_id = object_module
                .declare_data(&sym_base, Linkage::Local, false, false)
                .map_err(|e| CodegenError::Module(e.to_string()))?;
            let mut ops_bytes = vec![0u8; size_of::<SetOps>()];
            let key = offset_of!(SetOps, key);
            write_elem_layout(&mut ops_bytes, key, &k_layout, &k_ty, mir_module);

            let mut ops_desc = DataDescription::new();
            ops_desc.set_align(align_of::<SetOps>() as u64);
            ops_desc.define(ops_bytes.into_boxed_slice());
            write_elem_hooks(object_module, &mut ops_desc, key, (k_ret, k_rel, k_vis));
            for (off, func) in [
                (offset_of!(SetOps, hash), hash_fn),
                (offset_of!(SetOps, eq), eq_fn),
            ] {
                let fref = object_module.declare_func_in_data(func, &mut ops_desc);
                ops_desc.write_function_addr(off as u32, fref);
            }
            object_module
                .define_data(ops_data_id, &ops_desc)
                .map_err(|e| CodegenError::Module(e.to_string()))?;
            table.set_ops.insert(k_ty, ops_data_id);
        }

        Ok(table)
    }
}

/// Encode the same element contract for arrays, dictionary keys and values,
/// set keys and any compiler-generated stream slots.
fn write_elem_layout(
    bytes: &mut [u8],
    base: usize,
    layout: &TypeLayout,
    ty: &MirType,
    module: &MirModule,
) {
    let slot = &mut bytes[base..base + size_of::<ElemOps>()];
    for (offset, word) in [
        (offset_of!(ElemOps, elem_size), layout.size),
        (offset_of!(ElemOps, elem_align), layout.align),
    ] {
        slot[offset..offset + size_of::<usize>()].copy_from_slice(&word.to_le_bytes());
    }
    slot[offset_of!(ElemOps, ownership.is_send)] = u8::from(ty.is_send(module));
    slot[offset_of!(ElemOps, ownership.reaches_cycle)] = u8::from(ty.reaches_cycle(module));
}

fn write_elem_hooks(
    module: &mut ObjectModule,
    data: &mut DataDescription,
    base: usize,
    hooks: (Option<ClifFuncId>, Option<ClifFuncId>, Option<ClifFuncId>),
) {
    for (offset, hook) in [
        (offset_of!(ElemOps, retain), hooks.0),
        (offset_of!(ElemOps, release), hooks.1),
        (offset_of!(ElemOps, visit_strong), hooks.2),
    ] {
        if let Some(func) = hook {
            let fref = module.declare_func_in_data(func, data);
            data.write_function_addr((base + offset) as u32, fref);
        }
    }
}

fn ensure_rt_imports(
    object_module: &mut ObjectModule,
    call_conv: CallConv,
    slot: &mut Option<DescriptorRuntimeImports>,
) -> Result<DescriptorRuntimeImports, CodegenError> {
    if let Some(imports) = *slot {
        return Ok(imports);
    }
    let decl = |om: &mut ObjectModule, name: &str| -> Result<ClifFuncId, CodegenError> {
        let sig = known_runtime_signature(name, call_conv)
            .ok_or_else(|| CodegenError::Module(format!("missing runtime signature for {name}")))?;
        om.declare_function(name, Linkage::Import, &sig)
            .map_err(|e| CodegenError::Module(e.to_string()))
    };
    let imports = DescriptorRuntimeImports {
        rc_dec_acyclic: decl(object_module, symbols::RT_RC_DEC_ACYCLIC)?,
        rc_dec_cyclic: decl(object_module, symbols::RT_RC_DEC_CYCLIC)?,
        rc_inc: decl(object_module, symbols::RT_RC_INC)?,
        weak_destroy: decl(object_module, symbols::RT_WEAK_DESTROY)?,
        mutex_free: decl(object_module, symbols::RT_MUTEX_FREE)?,
        make_shared: decl(object_module, symbols::RT_MAKE_SHARED)?,
    };
    *slot = Some(imports);
    Ok(imports)
}

#[allow(clippy::too_many_arguments)]
fn emit_type_desc_for_layout(
    object_module: &mut ObjectModule,
    mir_module: &MirModule,
    layouts: &mut LayoutCache,
    call_conv: CallConv,
    sym_base: &str,
    type_id: u64,
    class_layout: &ClassLayout,
    flags: TypeFlags,
    drop_hook: Option<ClifFuncId>,
    owns_mutex: bool,
    rt_imports: &mut Option<DescriptorRuntimeImports>,
    output: &mut ClifOutput<'_>,
) -> Result<DataId, CodegenError> {
    let has_weak = class_layout.fields.iter().any(|f| f.is_weak);
    let has_strong_arc = class_layout
        .fields
        .iter()
        .any(|f| !f.is_weak && f.ty.needs_arc(mir_module));

    let destroy_fields = if owns_mutex || has_weak || has_strong_arc {
        let imports = ensure_rt_imports(object_module, call_conv, rt_imports)?;
        Some(emit_destroy_fields_fn(
            object_module,
            mir_module,
            layouts,
            call_conv,
            &format!("{sym_base}__destroy_fields"),
            &class_layout.fields,
            owns_mutex,
            imports,
            output,
        )?)
    } else {
        None
    };

    let visit_strong = if has_strong_arc {
        Some(emit_visit_strong_fn(
            object_module,
            mir_module,
            layouts,
            call_conv,
            &format!("{sym_base}__visit_strong"),
            &class_layout.fields,
            output,
        )?)
    } else {
        None
    };

    let promote_children = if has_strong_arc {
        let imports = ensure_rt_imports(object_module, call_conv, rt_imports)?;
        Some(emit_promote_children_fn(
            object_module,
            mir_module,
            layouts,
            call_conv,
            &format!("{sym_base}__promote_children"),
            &class_layout.fields,
            imports,
            output,
        )?)
    } else {
        None
    };

    let desc_sym = format!("{sym_base}__type_desc");
    let data_id = object_module
        .declare_data(&desc_sym, Linkage::Local, false, false)
        .map_err(|e| CodegenError::Module(e.to_string()))?;

    let mut bytes = vec![0u8; size_of::<TypeDesc>()];
    bytes[0..8].copy_from_slice(&type_id.to_le_bytes());
    bytes[8..16].copy_from_slice(&(class_layout.alloc_size as u64).to_le_bytes());
    bytes[16..24].copy_from_slice(&(class_layout.alloc_align as u64).to_le_bytes());
    bytes[24..32].copy_from_slice(&(class_layout.payload_offset as u64).to_le_bytes());
    bytes[32..36].copy_from_slice(&flags.bits().to_le_bytes());
    // bytes[36..40] = 0 padding; function pointers at 40, 48, 56, 64 filled via relocations.

    let mut desc = DataDescription::new();
    // Explicitly 8-byte aligned so low 3 tag bits in `ObjHeader::tagged_desc` are always zero!
    desc.set_align(8);
    desc.define(bytes.into_boxed_slice());

    if let Some(f) = drop_hook {
        let fref = object_module.declare_func_in_data(f, &mut desc);
        desc.write_function_addr(40, fref);
    }
    if let Some(f) = destroy_fields {
        let fref = object_module.declare_func_in_data(f, &mut desc);
        desc.write_function_addr(48, fref);
    }
    if let Some(f) = visit_strong {
        let fref = object_module.declare_func_in_data(f, &mut desc);
        desc.write_function_addr(56, fref);
    }
    if let Some(f) = promote_children {
        let fref = object_module.declare_func_in_data(f, &mut desc);
        desc.write_function_addr(64, fref);
    }

    object_module
        .define_data(data_id, &desc)
        .map_err(|e| CodegenError::Module(e.to_string()))?;
    Ok(data_id)
}

/// Emits `extern "C" fn(payload: *mut u8)` calling the class's compiled `Drop.drop(self)`.
fn emit_drop_hook_thunk(
    object_module: &mut ObjectModule,
    call_conv: CallConv,
    symbol: &str,
    payload_offset: usize,
    drop_clif_id: ClifFuncId,
    drop_abi: &FuncAbi,
    output: &mut ClifOutput<'_>,
) -> Result<ClifFuncId, CodegenError> {
    let mut sig = Signature::new(call_conv);
    sig.params.push(AbiParam::new(PTR_CLIF_TYPE)); // payload: *mut u8

    let thunk_id = object_module
        .declare_function(symbol, Linkage::Local, &sig)
        .map_err(|e| CodegenError::Module(e.to_string()))?;

    let mut ctx = object_module.make_context();
    ctx.func.signature = sig;
    let mut fb_ctx = FunctionBuilderContext::new();
    {
        let mut fb = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);
        let entry_bb = fb.create_block();
        fb.append_block_params_for_function_params(entry_bb);
        fb.switch_to_block(entry_bb);
        fb.seal_block(entry_bb);

        let payload_ptr = fb.block_params(entry_bb)[0];
        let obj_ptr = fb.ins().iadd_imm_s(payload_ptr, -(payload_offset as i64));
        let drop_ref = object_module.declare_func_in_func(drop_clif_id, fb.func);

        // `rt_rc_dec` sets `ObjHeader.count = 0` (`Dead`) and invalidates weaks before
        // invoking `drop_hook`. Compiled `Drop.drop(self)` follows owned-parameter ARC
        // conventions and emits `RcDec(self)` on exit (and may retain/release `self`
        // internally when projecting fields). Temporarily set `count = 2` so `drop_fn`'s
        // exit `RcDec` decrements `2 -> 1` without triggering a recursive destruction or
        // dead-object trap, then restore `0` (`Dead`) before returning to `rt_rc_dec` for
        // `destroy_fields` + deallocation.
        let sentinel = fb.ins().iconst(types::I64, 2);
        fb.ins()
            .store(MemFlagsData::trusted(), sentinel, obj_ptr, 0);

        match drop_abi.mode {
            FuncAbiMode::Direct => {
                fb.ins().call(drop_ref, &[obj_ptr]);
            }
            FuncAbiMode::ThreeExit => {
                let outcome_slot = fb.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    drop_abi.outcome_total_size.max(OUTCOME_HEADER_SIZE) as u32,
                    4,
                ));
                let outcome_ptr = fb.ins().stack_addr(PTR_CLIF_TYPE, outcome_slot, 0);
                let zero = fb.ins().iconst(types::I64, 0);
                fb.ins()
                    .store(MemFlagsData::trusted(), zero, outcome_ptr, 0);
                fb.ins()
                    .store(MemFlagsData::trusted(), zero, outcome_ptr, 8);
                fb.ins().call(drop_ref, &[outcome_ptr, obj_ptr]);
            }
        }

        let dead = fb.ins().iconst(types::I64, 0);
        fb.ins().store(MemFlagsData::trusted(), dead, obj_ptr, 0);

        fb.ins().return_(&[]);
        fb.finalize(object_module.target_config());
    }

    define_checked(object_module, thunk_id, symbol, &mut ctx, output)
}

#[allow(clippy::too_many_arguments)]
fn emit_destroy_fields_fn(
    object_module: &mut ObjectModule,
    mir_module: &MirModule,
    layouts: &mut LayoutCache,
    call_conv: CallConv,
    symbol: &str,
    fields: &[FieldLayout],
    owns_mutex: bool,
    imports: DescriptorRuntimeImports,
    output: &mut ClifOutput<'_>,
) -> Result<ClifFuncId, CodegenError> {
    let mut sig = Signature::new(call_conv);
    sig.params.push(AbiParam::new(PTR_CLIF_TYPE)); // payload: *mut u8

    let fn_id = object_module
        .declare_function(symbol, Linkage::Local, &sig)
        .map_err(|e| CodegenError::Module(e.to_string()))?;

    let mut ctx = object_module.make_context();
    ctx.func.signature = sig;
    let mut fb_ctx = FunctionBuilderContext::new();
    {
        let mut fb = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);
        let entry_bb = fb.create_block();
        fb.append_block_params_for_function_params(entry_bb);
        fb.switch_to_block(entry_bb);

        let payload_ptr = fb.block_params(entry_bb)[0];
        let rc_dec_acyclic_ref =
            object_module.declare_func_in_func(imports.rc_dec_acyclic, fb.func);
        let rc_dec_cyclic_ref = object_module.declare_func_in_func(imports.rc_dec_cyclic, fb.func);
        let weak_destroy_ref = object_module.declare_func_in_func(imports.weak_destroy, fb.func);

        // The lock allocation is separate from the ARC box. Its last
        // internal pin goes away after users, parked waiters and cleanup
        // actions have all finished, even when the payload has no ARC fields.
        if owns_mutex {
            let release = object_module.declare_func_in_func(imports.mutex_free, fb.func);
            let lock = fb.ins().load(
                PTR_CLIF_TYPE,
                MemFlagsData::trusted(),
                payload_ptr,
                fields[0].offset as i32,
            );
            fb.ins().call(release, &[lock]);
        }

        for field in fields {
            let field_addr = if field.offset == 0 {
                payload_ptr
            } else {
                fb.ins().iadd_imm_s(payload_ptr, field.offset as i64)
            };
            if field.is_weak {
                fb.ins().call(weak_destroy_ref, &[field_addr]);
            } else if field.ty.needs_arc(mir_module) {
                emit_walk_arc_value(
                    &mut fb,
                    mir_module,
                    layouts,
                    field_addr,
                    &field.ty,
                    &mut |fb, handle_val, is_cyclic| {
                        let callee = if is_cyclic {
                            rc_dec_cyclic_ref
                        } else {
                            rc_dec_acyclic_ref
                        };
                        fb.ins().call(callee, &[handle_val]);
                    },
                );
            }
        }

        fb.ins().return_(&[]);
        fb.seal_all_blocks();
        fb.finalize(object_module.target_config());
    }

    define_checked(object_module, fn_id, symbol, &mut ctx, output)
}

#[allow(clippy::too_many_arguments)]
fn emit_visit_strong_fn(
    object_module: &mut ObjectModule,
    mir_module: &MirModule,
    layouts: &mut LayoutCache,
    call_conv: CallConv,
    symbol: &str,
    fields: &[FieldLayout],
    output: &mut ClifOutput<'_>,
) -> Result<ClifFuncId, CodegenError> {
    let mut sig = Signature::new(call_conv);
    sig.params.push(AbiParam::new(PTR_CLIF_TYPE)); // payload: *mut u8
    sig.params.push(AbiParam::new(PTR_CLIF_TYPE)); // callback: VisitCallbackFn
    sig.params.push(AbiParam::new(PTR_CLIF_TYPE)); // ctx: *mut u8

    let fn_id = object_module
        .declare_function(symbol, Linkage::Local, &sig)
        .map_err(|e| CodegenError::Module(e.to_string()))?;

    let mut ctx = object_module.make_context();
    ctx.func.signature = sig;
    let mut fb_ctx = FunctionBuilderContext::new();
    {
        let mut fb = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);
        let entry_bb = fb.create_block();
        fb.append_block_params_for_function_params(entry_bb);
        fb.switch_to_block(entry_bb);

        let payload_ptr = fb.block_params(entry_bb)[0];
        let callback_ptr = fb.block_params(entry_bb)[1];
        let ctx_ptr = fb.block_params(entry_bb)[2];

        let mut cb_sig = Signature::new(call_conv);
        cb_sig.params.push(AbiParam::new(PTR_CLIF_TYPE));
        cb_sig.params.push(AbiParam::new(PTR_CLIF_TYPE));
        let cb_sig_ref = fb.import_signature(cb_sig);

        for field in fields {
            if field.is_weak || !field.ty.needs_arc(mir_module) {
                continue;
            }
            let field_addr = if field.offset == 0 {
                payload_ptr
            } else {
                fb.ins().iadd_imm_s(payload_ptr, field.offset as i64)
            };
            emit_walk_arc_value(
                &mut fb,
                mir_module,
                layouts,
                field_addr,
                &field.ty,
                &mut |fb, handle_val, _is_cyclic| {
                    let is_non_null = fb.ins().icmp_imm_s(IntCC::NotEqual, handle_val, 0);
                    let bb_call = fb.create_block();
                    let bb_cont = fb.create_block();
                    fb.ins().brif(is_non_null, bb_call, &[], bb_cont, &[]);
                    fb.switch_to_block(bb_call);
                    fb.ins()
                        .call_indirect(cb_sig_ref, callback_ptr, &[handle_val, ctx_ptr]);
                    fb.ins().jump(bb_cont, &[]);
                    fb.switch_to_block(bb_cont);
                },
            );
        }

        fb.ins().return_(&[]);
        fb.seal_all_blocks();
        fb.finalize(object_module.target_config());
    }

    define_checked(object_module, fn_id, symbol, &mut ctx, output)
}

#[allow(clippy::too_many_arguments)]
fn emit_promote_children_fn(
    object_module: &mut ObjectModule,
    mir_module: &MirModule,
    layouts: &mut LayoutCache,
    call_conv: CallConv,
    symbol: &str,
    fields: &[FieldLayout],
    imports: DescriptorRuntimeImports,
    output: &mut ClifOutput<'_>,
) -> Result<ClifFuncId, CodegenError> {
    let mut sig = Signature::new(call_conv);
    sig.params.push(AbiParam::new(PTR_CLIF_TYPE)); // payload: *mut u8

    let fn_id = object_module
        .declare_function(symbol, Linkage::Local, &sig)
        .map_err(|e| CodegenError::Module(e.to_string()))?;

    let mut ctx = object_module.make_context();
    ctx.func.signature = sig;
    let mut fb_ctx = FunctionBuilderContext::new();
    {
        let mut fb = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);
        let entry_bb = fb.create_block();
        fb.append_block_params_for_function_params(entry_bb);
        fb.switch_to_block(entry_bb);

        let payload_ptr = fb.block_params(entry_bb)[0];
        let make_shared_ref = object_module.declare_func_in_func(imports.make_shared, fb.func);

        for field in fields {
            if field.is_weak || !field.ty.needs_arc(mir_module) {
                continue;
            }
            let field_addr = if field.offset == 0 {
                payload_ptr
            } else {
                fb.ins().iadd_imm_s(payload_ptr, field.offset as i64)
            };
            emit_walk_arc_value(
                &mut fb,
                mir_module,
                layouts,
                field_addr,
                &field.ty,
                &mut |fb, handle_val, _is_cyclic| {
                    fb.ins().call(make_shared_ref, &[handle_val]);
                },
            );
        }

        fb.ins().return_(&[]);
        fb.seal_all_blocks();
        fb.finalize(object_module.target_config());
    }

    define_checked(object_module, fn_id, symbol, &mut ctx, output)
}

#[allow(clippy::too_many_arguments)]
fn emit_elem_retain_hook(
    object_module: &mut ObjectModule,
    mir_module: &MirModule,
    layouts: &mut LayoutCache,
    call_conv: CallConv,
    symbol: &str,
    elem_ty: &MirType,
    imports: DescriptorRuntimeImports,
    output: &mut ClifOutput<'_>,
) -> Result<ClifFuncId, CodegenError> {
    let mut sig = Signature::new(call_conv);
    sig.params.push(AbiParam::new(PTR_CLIF_TYPE));
    let fn_id = object_module
        .declare_function(symbol, Linkage::Local, &sig)
        .map_err(|e| CodegenError::Module(e.to_string()))?;

    let mut ctx = object_module.make_context();
    ctx.func.signature = sig;
    let mut fb_ctx = FunctionBuilderContext::new();
    {
        let mut fb = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);
        let entry_bb = fb.create_block();
        fb.append_block_params_for_function_params(entry_bb);
        fb.switch_to_block(entry_bb);
        let elem_ptr = fb.block_params(entry_bb)[0];
        let rc_inc_ref = object_module.declare_func_in_func(imports.rc_inc, fb.func);
        emit_walk_arc_value(
            &mut fb,
            mir_module,
            layouts,
            elem_ptr,
            elem_ty,
            &mut |fb, handle_val, _| {
                fb.ins().call(rc_inc_ref, &[handle_val]);
            },
        );
        fb.ins().return_(&[]);
        fb.seal_all_blocks();
        fb.finalize(object_module.target_config());
    }
    define_checked(object_module, fn_id, symbol, &mut ctx, output)
}

#[allow(clippy::too_many_arguments)]
fn emit_elem_release_hook(
    object_module: &mut ObjectModule,
    mir_module: &MirModule,
    layouts: &mut LayoutCache,
    call_conv: CallConv,
    symbol: &str,
    elem_ty: &MirType,
    imports: DescriptorRuntimeImports,
    output: &mut ClifOutput<'_>,
) -> Result<ClifFuncId, CodegenError> {
    let field = FieldLayout {
        offset: 0,
        ty: elem_ty.clone(),
        size: 0,
        align: 1,
        is_weak: false,
    };
    emit_destroy_fields_fn(
        object_module,
        mir_module,
        layouts,
        call_conv,
        symbol,
        &[field],
        false,
        imports,
        output,
    )
}

#[allow(clippy::too_many_arguments)]
fn emit_elem_visit_hook(
    object_module: &mut ObjectModule,
    mir_module: &MirModule,
    layouts: &mut LayoutCache,
    call_conv: CallConv,
    symbol: &str,
    elem_ty: &MirType,
    output: &mut ClifOutput<'_>,
) -> Result<ClifFuncId, CodegenError> {
    let field = FieldLayout {
        offset: 0,
        ty: elem_ty.clone(),
        size: 0,
        align: 1,
        is_weak: false,
    };
    emit_visit_strong_fn(
        object_module,
        mir_module,
        layouts,
        call_conv,
        symbol,
        &[field],
        output,
    )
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
                let handle = fb
                    .ins()
                    .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), base_addr, 0);
                let cyclic = ty.reaches_cycle(mir_module) || ty.can_cycle(mir_module);
                on_handle(fb, handle, cyclic);
            }
        }

        // Closure: `{ fn_ptr @ 0, env_ptr @ 8 }`. Only `env_ptr` is an ARC handle.
        MirType::Closure { .. } => {
            let env_ptr = fb.ins().load(
                PTR_CLIF_TYPE,
                MemFlagsData::trusted(),
                base_addr,
                PTR_SIZE as i32,
            );
            on_handle(fb, env_ptr, true);
        }

        // Existential: `{ payload @ 0, witness @ 8 }`. `payload` is an ARC handle.
        MirType::Existential { .. } => {
            let payload_ptr = fb
                .ins()
                .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), base_addr, 0);
            on_handle(fb, payload_ptr, true);
        }

        MirType::Tuple(elems) => {
            let tl = layouts.tuple_layout(mir_module, elems);
            for f in &tl.fields {
                if f.ty.needs_arc(mir_module) {
                    let faddr = if f.offset == 0 {
                        base_addr
                    } else {
                        fb.ins().iadd_imm_s(base_addr, f.offset as i64)
                    };
                    emit_walk_arc_value(fb, mir_module, layouts, faddr, &f.ty, on_handle);
                }
            }
        }

        MirType::Struct(sid) => {
            let sl = layouts.struct_layout(mir_module, *sid).clone();
            for f in &sl.fields {
                if !f.is_weak && f.ty.needs_arc(mir_module) {
                    let faddr = if f.offset == 0 {
                        base_addr
                    } else {
                        fb.ins().iadd_imm_s(base_addr, f.offset as i64)
                    };
                    emit_walk_arc_value(fb, mir_module, layouts, faddr, &f.ty, on_handle);
                }
            }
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
            let tag = fb
                .ins()
                .load(types::I32, MemFlagsData::trusted(), base_addr, 0);
            let done_bb = fb.create_block();
            for v in arc_variants {
                let is_tag = fb.ins().icmp_imm_s(IntCC::Equal, tag, v.tag as i64);
                let match_bb = fb.create_block();
                let next_bb = fb.create_block();
                fb.ins().brif(is_tag, match_bb, &[], next_bb, &[]);

                fb.switch_to_block(match_bb);
                for f in &v.fields {
                    if f.ty.needs_arc(mir_module) {
                        let faddr = fb.ins().iadd_imm_s(base_addr, f.offset as i64);
                        emit_walk_arc_value(fb, mir_module, layouts, faddr, &f.ty, on_handle);
                    }
                }
                fb.ins().jump(done_bb, &[]);

                fb.switch_to_block(next_bb);
            }
            fb.ins().jump(done_bb, &[]);
            fb.switch_to_block(done_bb);
        }
    }
}

/// Emits a uniform `ThreeExit` existential unboxing thunk
/// `(outcome_ptr, payload_obj_ptr, user_args...) -> u8` for one method in a
/// `WitnessTable`.
///
/// The thunk extracts the concrete `self` value from `payload_obj_ptr` (retaining
/// ARC handles because the callee consumes its `self` parameter), forwards any
/// additional arguments, invokes `method_clif_id`, and returns `CallStatus`.
#[allow(clippy::too_many_arguments)]
fn emit_witness_method_thunk(
    object_module: &mut ObjectModule,
    mir_module: &MirModule,
    layouts: &mut LayoutCache,
    call_conv: CallConv,
    symbol: &str,
    concrete_ty: &MirType,
    method_fid: FuncId,
    method_clif_id: ClifFuncId,
    method_abi: &FuncAbi,
    imports: DescriptorRuntimeImports,
    output: &mut ClifOutput<'_>,
) -> Result<ClifFuncId, CodegenError> {
    let method_fn = mir_module
        .function(method_fid)
        .ok_or_else(|| CodegenError::InvalidMir {
            function: symbol.to_owned(),
            message: format!("unknown witness method function {method_fid}"),
            span: finch_diagnostics::Span::DUMMY,
        })?;
    let mut sig = Signature::new(call_conv);
    sig.params.push(AbiParam::new(PTR_CLIF_TYPE)); // outcome_ptr
    sig.params.push(AbiParam::new(PTR_CLIF_TYPE)); // payload_obj_ptr
    for &param_local in method_fn.params.iter().skip(1) {
        let pty = &method_fn.locals[param_local.index()].ty;
        let playout = layouts.type_layout(mir_module, pty);
        match playout.repr {
            StorageRepr::ZeroSized => {}
            StorageRepr::Scalar(t) => sig.params.push(AbiParam::new(t)),
            StorageRepr::Memory { .. } => sig.params.push(AbiParam::new(PTR_CLIF_TYPE)),
        }
    }
    sig.returns.push(AbiParam::new(types::I8));

    let fn_id = object_module
        .declare_function(symbol, Linkage::Local, &sig)
        .map_err(|e| CodegenError::Module(e.to_string()))?;

    let mut ctx = object_module.make_context();
    ctx.func.signature = sig;
    let mut fb_ctx = FunctionBuilderContext::new();
    {
        let mut fb = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);
        let entry_bb = fb.create_block();
        fb.append_block_params_for_function_params(entry_bb);
        fb.switch_to_block(entry_bb);

        let entry_params: Vec<Value> = fb.block_params(entry_bb).to_vec();
        let outcome_ptr = entry_params[0];
        let payload_obj_ptr = entry_params[1];

        let mut call_args = Vec::new();
        let payload_out_addr = fb.ins().iadd_imm_s(outcome_ptr, OUTCOME_HEADER_SIZE as i64);
        match method_abi.mode {
            FuncAbiMode::ThreeExit => {
                call_args.push(outcome_ptr);
            }
            FuncAbiMode::Direct => {
                if method_abi.has_sret {
                    call_args.push(payload_out_addr);
                }
            }
        }

        if let Some(&self_local) = method_fn.params.first() {
            let self_ty = method_fn.locals[self_local.index()].ty.clone();
            let self_layout = layouts.type_layout(mir_module, &self_ty);
            let rc_inc_ref = object_module.declare_func_in_func(imports.rc_inc, fb.func);

            if matches!(concrete_ty, MirType::Class(_)) {
                fb.ins().call(rc_inc_ref, &[payload_obj_ptr]);
                call_args.push(payload_obj_ptr);
            } else {
                let box_layout = layouts.boxed_value_layout(mir_module, concrete_ty);
                let payload_addr = fb
                    .ins()
                    .iadd_imm_s(payload_obj_ptr, box_layout.payload_offset as i64);
                if self_ty.needs_arc(mir_module) {
                    emit_walk_arc_value(
                        &mut fb,
                        mir_module,
                        layouts,
                        payload_addr,
                        &self_ty,
                        &mut |fb, handle_val, _is_cyclic| {
                            fb.ins().call(rc_inc_ref, &[handle_val]);
                        },
                    );
                }
                match self_layout.repr {
                    StorageRepr::ZeroSized => {}
                    StorageRepr::Scalar(clif_ty) => {
                        let v = fb
                            .ins()
                            .load(clif_ty, MemFlagsData::trusted(), payload_addr, 0);
                        call_args.push(v);
                    }
                    StorageRepr::Memory { size, align } => {
                        let ss = fb.create_sized_stack_slot(StackSlotData::new(
                            StackSlotKind::ExplicitSlot,
                            size.max(8) as u32,
                            align.max(8).trailing_zeros() as u8,
                        ));
                        let copy_addr = fb.ins().stack_addr(PTR_CLIF_TYPE, ss, 0);
                        emit_memcpy(&mut fb, copy_addr, payload_addr, size, align);
                        call_args.push(copy_addr);
                    }
                }
            }
        }

        for &extra_arg in &entry_params[2..] {
            call_args.push(extra_arg);
        }

        let method_fref = object_module.declare_func_in_func(method_clif_id, fb.func);
        let call_inst = fb.ins().call(method_fref, &call_args);

        match method_abi.mode {
            FuncAbiMode::ThreeExit => {
                let status = fb.inst_results(call_inst)[0];
                fb.ins().return_(&[status]);
            }
            FuncAbiMode::Direct => {
                let ret_layout = layouts.type_layout(mir_module, &method_fn.return_ty);
                if !method_abi.has_sret && ret_layout.size > 0 {
                    let ret_val = fb.inst_results(call_inst)[0];
                    fb.ins()
                        .store(MemFlagsData::trusted(), ret_val, payload_out_addr, 0);
                }
                let status_ok = fb.ins().iconst(types::I8, CallStatus::Ok.as_u8() as i64);
                fb.ins().store(
                    MemFlagsData::trusted(),
                    status_ok,
                    outcome_ptr,
                    OUTCOME_STATUS_OFFSET as i32,
                );
                let flags_val = if ret_layout.size > 0 {
                    OUTCOME_FLAG_PAYLOAD_INITIALIZED
                } else {
                    0
                };
                let flags_c = fb.ins().iconst(types::I8, flags_val as i64);
                fb.ins().store(
                    MemFlagsData::trusted(),
                    flags_c,
                    outcome_ptr,
                    OUTCOME_FLAGS_OFFSET as i32,
                );
                fb.ins().return_(&[status_ok]);
            }
        }

        fb.seal_all_blocks();
        fb.finalize(object_module.target_config());
    }

    define_checked(object_module, fn_id, symbol, &mut ctx, output)
}

/// Deterministic FNV-1a 64-bit hash for generating stable `TypeDesc::type_id` values.
fn stable_type_id(name: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in name.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Sanitizes a MIR nominal display name into an identifier-safe symbol suffix.
pub fn sanitize_symbol(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push_str("anon");
    }
    out
}
