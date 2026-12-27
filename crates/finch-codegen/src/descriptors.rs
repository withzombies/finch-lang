//! Static runtime descriptor emission: 8-byte-aligned `finch_abi::TypeDesc`,
//! `finch_abi::WitnessTable`, `ElemOps`, `DictOps` and `SetOps`, with the
//! generated functions that they name.

mod hooks;
mod types;

use core::mem::{align_of, offset_of, size_of};
use std::collections::{HashMap, HashSet};

use cranelift_codegen::ir::Type;
use cranelift_codegen::ir::types::{I8, I64};
use cranelift_codegen::isa::CallConv;
use cranelift_module::{DataId, FuncId as ClifFuncId, Linkage, Module};
use cranelift_object::ObjectModule;
use finch_abi::collections::{DictOps, ElemOps, SetOps};
use finch_abi::{CACHE_LINE_BYTES, SupportedTarget, TypeDesc, TypeFlags, WitnessTable};
use finch_mir::{
    ClassDef, ClassId, ClassKind, FuncId, MirModule, MirType, Rvalue, StatementKind, TaskCaptures,
    WitnessTableDef, WitnessTableId,
};

use self::hooks::Action;
pub(crate) use self::hooks::emit_walk_arc_value;
use self::types::{Collections, Unique};
use crate::abi::{FuncAbi, FuncAbiMode, known_runtime_signature};
use crate::error::CodegenError;
use crate::isa::default_call_conv;
use crate::layout::{ClassLayout, FieldLayout, LayoutCache, PTR_CLIF_TYPE, PTR_SIZE};
use crate::lower::emit::{CallSites, ClifOutput, constant, signature};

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
    /// Closure environment `TypeDesc` data symbols by capture types.
    closure_env_descs: HashMap<EnvShape, DataId>,
    /// What a new task captures itself.
    captured: TaskCaptures,
    /// Static `ElemOps` data symbol keyed by array element type.
    pub array_elem_ops: HashMap<MirType, DataId>,
    /// Static `DictOps` data symbol keyed by `(key_ty, val_ty)`.
    pub dict_ops: HashMap<(MirType, MirType), DataId>,
    /// Static `SetOps` data symbol keyed by element `key_ty`.
    pub set_ops: HashMap<MirType, DataId>,
    /// The calls in functions between a Finch caller and a Finch method.
    pub(crate) passed: Vec<CallSites>,
}

/// The types that a closure captures, and whether a task captures the closure.
type EnvShape = (Vec<MirType>, bool);

/// Everything that the descriptors of a module are made from.
struct Emitter<'a, 'o> {
    module: &'a mut ObjectModule,
    mir: &'a MirModule,
    layouts: &'a mut LayoutCache,
    func_ids: &'a HashMap<FuncId, ClifFuncId>,
    func_abis: &'a HashMap<FuncId, FuncAbi>,
    conv: CallConv,
    captured: TaskCaptures,
    passed: Vec<CallSites>,
    output: &'a mut ClifOutput<'o>,
}

/// Offsets of functions in a descriptor.
type Hooks = Vec<(usize, ClifFuncId)>;

fn invalid(message: String) -> CodegenError {
    CodegenError::InvalidMir {
        function: "<descriptors>".to_owned(),
        message,
        span: finch_diagnostics::Span::DUMMY,
    }
}

impl DescriptorTable {
    pub(crate) fn emit(
        object_module: &mut ObjectModule,
        mir_module: &MirModule,
        layouts: &mut LayoutCache,
        func_ids: &HashMap<FuncId, ClifFuncId>,
        func_abis: &HashMap<FuncId, FuncAbi>,
        target: SupportedTarget,
        output: &mut ClifOutput<'_>,
    ) -> Result<Self, CodegenError> {
        let mut table = Self::default();
        let mut emitter = Emitter {
            module: object_module,
            mir: mir_module,
            layouts,
            func_ids,
            func_abis,
            conv: default_call_conv(target),
            captured: TaskCaptures::of(mir_module),
            passed: Vec::new(),
            output,
        };
        for class in &mir_module.classes {
            let id = emitter.class(class)?;
            table.class_descs.insert(class.id, id);
        }
        emitter.closures(&mut table)?;
        for witness in &mir_module.witness_tables {
            emitter.witness(witness, &mut table)?;
        }

        let types = Collections::of(mir_module);
        for (index, ty) in types.elements.order.into_iter().enumerate() {
            let symbol = format!("__finch_elem_ops_{index}");
            let mut bytes = vec![0; size_of::<ElemOps>()];
            let hooks = emitter.slot(&symbol, &mut bytes, 0, &ty)?;
            let align = align_of::<ElemOps>();
            let id = constant(emitter.module, Some(&symbol), align, bytes, &hooks, &[])?;
            table.array_elem_ops.insert(ty, id);
        }
        for (index, (key, value)) in types.entries.order.into_iter().enumerate() {
            let symbol = format!("__finch_dict_ops_{index}");
            let mut bytes = vec![0; size_of::<DictOps>()];
            let at = offset_of!(DictOps, key);
            let mut hooks = emitter.slot(&format!("{symbol}__key"), &mut bytes, at, &key)?;
            let at = offset_of!(DictOps, val);
            hooks.extend(emitter.slot(&format!("{symbol}__value"), &mut bytes, at, &value)?);
            let [hash, eq] = emitter.key_functions(&key)?;
            hooks.push((offset_of!(DictOps, hash), hash));
            hooks.push((offset_of!(DictOps, eq), eq));
            let align = align_of::<DictOps>();
            let id = constant(emitter.module, Some(&symbol), align, bytes, &hooks, &[])?;
            table.dict_ops.insert((key, value), id);
        }
        for (index, key) in types.members.order.into_iter().enumerate() {
            let symbol = format!("__finch_set_ops_{index}");
            let mut bytes = vec![0; size_of::<SetOps>()];
            let at = offset_of!(SetOps, key);
            let mut hooks = emitter.slot(&format!("{symbol}__key"), &mut bytes, at, &key)?;
            let [hash, eq] = emitter.key_functions(&key)?;
            hooks.push((offset_of!(SetOps, hash), hash));
            hooks.push((offset_of!(SetOps, eq), eq));
            let align = align_of::<SetOps>();
            let id = constant(emitter.module, Some(&symbol), align, bytes, &hooks, &[])?;
            table.set_ops.insert(key, id);
        }
        table.captured = emitter.captured;
        table.passed = emitter.passed;
        Ok(table)
    }

    /// The description of what the closure literal `func` captures.
    pub(crate) fn closure_env(&self, func: FuncId, types: Vec<MirType>) -> Option<DataId> {
        let captured = self.captured.closures.contains(&func);
        self.closure_env_descs.get(&(types, captured)).copied()
    }
}

/// Keep other counters out of the cache lines of this object. Allocation and
/// release read the size from its description, so nothing else has to know.
fn own_lines(mut layout: ClassLayout) -> ClassLayout {
    layout.alloc_align = layout.alloc_align.max(CACHE_LINE_BYTES);
    layout.alloc_size = layout.alloc_size.next_multiple_of(layout.alloc_align);
    layout
}

impl Emitter<'_, '_> {
    /// Imports a runtime function. Cranelift returns the same ID each time.
    fn runtime(&mut self, name: &str) -> Result<ClifFuncId, CodegenError> {
        let sig = known_runtime_signature(name, self.conv)
            .ok_or_else(|| CodegenError::Module(format!("missing runtime signature for {name}")))?;
        Ok(self.module.declare_function(name, Linkage::Import, &sig)?)
    }

    fn class(&mut self, class: &ClassDef) -> Result<DataId, CodegenError> {
        let mut layout = self.layouts.class_layout(self.mir, class.id).clone();
        if self.captured.classes.contains(&class.id) {
            layout = own_lines(layout);
        }
        let id = class.id.raw();
        let symbol = format!("__finch_class_{id}_{}", sanitize_symbol(&class.name));
        let drop_hook = match class.drop_fn.filter(|_| class.has_drop) {
            Some(function) => {
                let abis = self.func_abis;
                let (Some(&code), Some(abi)) = (self.func_ids.get(&function), abis.get(&function))
                else {
                    let name = &class.name;
                    let message = format!("class `{name}` references unknown drop_fn {function}");
                    return Err(invalid(message));
                };
                let symbol = format!("{symbol}__drop_hook");
                Some(self.drop_hook(&symbol, layout.payload_offset, code, abi)?)
            }
            None => None,
        };
        let mutex = matches!(class.kind, ClassKind::MutexStorage);
        self.type_desc(&symbol, &layout, class.type_flags(), drop_hook, mutex)
    }

    /// The environments of closures, by the types that they capture.
    fn closures(&mut self, table: &mut DescriptorTable) -> Result<(), CodegenError> {
        // AllocClosure descriptors are keyed by capture shape, unlike
        // the synthetic environment classes in the storage graph.
        let shape = |class: &ClassDef| -> Vec<MirType> {
            class.fields.iter().map(|field| field.ty.clone()).collect()
        };
        let cyclic: HashSet<_> = self
            .mir
            .classes
            .iter()
            .filter(|class| class.kind == ClassKind::ClosureEnv && class.can_cycle)
            .map(shape)
            .collect();
        let mut shapes = Unique::<EnvShape>::default();
        for function in &self.mir.functions {
            for statement in function.blocks.iter().flat_map(|block| &block.statements) {
                if let StatementKind::Assign { value, .. } = &statement.kind
                    && let Rvalue::AllocClosure { func, captures } = value
                    && !captures.is_empty()
                {
                    let ty = |operand| self.mir.operand_ty(function, operand);
                    let types = captures.iter().map(ty);
                    let types = types.map(|ty| ty.unwrap_or(MirType::RawPtr)).collect();
                    shapes.add(&(types, self.captured.closures.contains(func)));
                }
            }
        }
        for (index, (types, captured)) in shapes.order.into_iter().enumerate() {
            let mut layout = self.layouts.closure_env_layout(self.mir, &types);
            if captured {
                layout = own_lines(layout);
            }
            let mut flags = TypeFlags::empty();
            if types.iter().all(|ty| ty.is_send(self.mir)) {
                flags |= TypeFlags::SHAREABLE;
            }
            // The environment may itself hold the last external alias.
            if cyclic.contains(&types) {
                flags |= TypeFlags::CAN_CYCLE;
            }
            if types.iter().any(|ty| ty.reaches_cycle(self.mir)) {
                flags |= TypeFlags::REACHES_CYCLE;
            }
            let symbol = format!("__finch_closure_env_{index}");
            let id = self.type_desc(&symbol, &layout, flags, None, false)?;
            table.closure_env_descs.insert((types, captured), id);
        }
        Ok(())
    }

    /// A witness table, its methods and the box for a value of its type.
    fn witness(
        &mut self,
        witness: &WitnessTableDef,
        table: &mut DescriptorTable,
    ) -> Result<(), CodegenError> {
        let name = format!("{}_{}", witness.id.raw(), sanitize_symbol(&witness.name));
        let class = match &witness.concrete_ty {
            MirType::Class(id) => table.class_descs.get(id).copied(),
            _ => None,
        };
        let boxed = match class {
            Some(class) => class,
            None => {
                let ty = &witness.concrete_ty;
                let mut layout = self.layouts.boxed_value_layout(self.mir, ty);
                if self.captured.boxes.contains(&witness.id) {
                    layout = own_lines(layout);
                }
                let symbol = format!("__finch_wt_box_{name}");
                self.type_desc(&symbol, &layout, witness.type_flags, None, false)?
            }
        };
        table.witness_box_descs.insert(witness.id, boxed);

        // Slots `0..N` store raw monomorphized method pointers (used by direct
        // raw witness calls), and slots `N..2*N` store uniform `ThreeExit`
        // existential-unboxing thunks `(outcome_ptr, payload_obj_ptr, args...) -> u8`
        // dispatched dynamically through `ExistentialBox.witness`.
        let count = witness.methods.len();
        let mut methods = Vec::with_capacity(2 * count);
        for (slot, id) in witness.methods.iter().enumerate() {
            let Some(&function) = self.func_ids.get(id) else {
                let message = format!("witness table `{name}` references unknown function {id}");
                return Err(invalid(message));
            };
            let symbol = format!("__finch_wt_thunk_{name}_s{slot}");
            let thunk = self.witness_thunk(&symbol, &witness.concrete_ty, *id, function)?;
            methods.push((slot * PTR_SIZE, function));
            methods.push(((count + slot) * PTR_SIZE, thunk));
        }
        let symbol = format!("__finch_wt_methods_{name}");
        let bytes = vec![0; (2 * count).max(1) * PTR_SIZE];
        let methods = constant(self.module, Some(&symbol), PTR_SIZE, bytes, &methods, &[])?;

        let mut bytes = vec![0; size_of::<WitnessTable>()];
        // The ABI records the leading protocol. Marker-only boxes have no slots.
        let leading = witness.traits.first().map_or(0, |id| u64::from(id.raw()));
        write_word(&mut bytes, offset_of!(WitnessTable, trait_id), leading);
        write_word(
            &mut bytes,
            offset_of!(WitnessTable, method_count),
            count as u64,
        );
        let parts = [
            (offset_of!(WitnessTable, type_desc), boxed),
            (offset_of!(WitnessTable, methods), methods),
        ];
        let symbol = format!("__finch_wt_{name}");
        let id = constant(self.module, Some(&symbol), PTR_SIZE, bytes, &[], &parts)?;
        table.witness_tables.insert(witness.id, id);
        Ok(())
    }

    fn type_desc(
        &mut self,
        symbol: &str,
        layout: &ClassLayout,
        flags: TypeFlags,
        drop_hook: Option<ClifFuncId>,
        mutex: bool,
    ) -> Result<DataId, CodegenError> {
        let fields = layout.fields.as_slice();
        let owns = |field: &FieldLayout| !field.is_weak && field.ty.needs_arc(self.mir);
        let owns = fields.iter().any(owns);
        let has_weak = fields.iter().any(|field| field.is_weak);
        let mut hooks: Hooks = Vec::new();
        hooks.extend(drop_hook.map(|hook| (offset_of!(TypeDesc, drop_hook), hook)));
        for (needed, offset, name, action) in [
            (
                owns || has_weak || mutex,
                offset_of!(TypeDesc, destroy_fields),
                "destroy_fields",
                Action::Release { mutex },
            ),
            (
                owns,
                offset_of!(TypeDesc, visit_strong),
                "visit_strong",
                Action::Visit,
            ),
            (
                owns,
                offset_of!(TypeDesc, promote_children),
                "promote_children",
                Action::Promote,
            ),
        ] {
            if needed {
                hooks.push((
                    offset,
                    self.walk(&format!("{symbol}__{name}"), fields, action)?,
                ));
            }
        }
        let bytes = type_desc_bytes(
            stable_type_id(symbol),
            layout.alloc_size,
            layout.alloc_align,
            layout.payload_offset,
            flags,
        );
        // The low three bits of `ObjHeader::tagged_desc` hold a tag.
        let symbol = format!("{symbol}__type_desc");
        constant(self.module, Some(&symbol), PTR_SIZE, bytes, &hooks, &[])
    }

    /// Describe a value in a slot of an array, dictionary, set or stream.
    fn slot(
        &mut self,
        symbol: &str,
        bytes: &mut [u8],
        base: usize,
        ty: &MirType,
    ) -> Result<Hooks, CodegenError> {
        let layout = self.layouts.type_layout(self.mir, ty);
        let word = |offset| base + offset;
        write_word(
            bytes,
            word(offset_of!(ElemOps, elem_size)),
            layout.size as u64,
        );
        write_word(
            bytes,
            word(offset_of!(ElemOps, elem_align)),
            layout.align as u64,
        );
        bytes[word(offset_of!(ElemOps, ownership.is_send))] = u8::from(ty.is_send(self.mir));
        bytes[word(offset_of!(ElemOps, ownership.reaches_cycle))] =
            u8::from(ty.reaches_cycle(self.mir));
        if !ty.needs_arc(self.mir) {
            return Ok(Vec::new());
        }
        let fields = [FieldLayout {
            offset: 0,
            ty: ty.clone(),
            size: layout.size,
            align: layout.align,
            is_weak: false,
        }];
        [
            (offset_of!(ElemOps, retain), "retain", Action::Retain),
            (
                offset_of!(ElemOps, release),
                "release",
                Action::Release { mutex: false },
            ),
            (offset_of!(ElemOps, visit_strong), "visit", Action::Visit),
        ]
        .into_iter()
        .map(|(offset, name, action)| {
            let hook = self.walk(&format!("{symbol}__{name}"), &fields, action)?;
            Ok((word(offset), hook))
        })
        .collect()
    }

    /// The functions that hash and compare the keys of a hash table.
    fn key_functions(&mut self, ty: &MirType) -> Result<[ClifFuncId; 2], CodegenError> {
        let hash: (&[Type], Type) = (&[PTR_CLIF_TYPE, I64, I64], I64);
        let eq: (&[Type], Type) = (&[PTR_CLIF_TYPE; 2], I8);
        if let Some(&(hash_id, eq_id)) = self.mir.key_callbacks.get(ty) {
            // A callback gets addresses of live key slots. Reject any MIR
            // that would pass a value by the wrong convention or width.
            let callback = |id, (params, result): (&[Type], Type)| {
                let valid = self.func_abis.get(&id).is_some_and(|abi| {
                    let types = |slots: &[cranelift_codegen::ir::AbiParam]| -> Vec<_> {
                        slots.iter().map(|slot| slot.value_type).collect()
                    };
                    abi.mode == FuncAbiMode::Direct
                        && types(&abi.signature.params) == params
                        && types(&abi.signature.returns) == [result]
                });
                let function = self.func_ids.get(&id).filter(|_| valid);
                function.copied().ok_or_else(|| {
                    CodegenError::Module(format!("invalid key callback {id} for {ty:?}"))
                })
            };
            return Ok([callback(hash_id, hash)?, callback(eq_id, eq)?]);
        }
        let names = match ty {
            MirType::String => ["rt_key_hash_string", "rt_key_eq_string"],
            MirType::Bool | MirType::Int { bits: 8, .. } => ["rt_key_hash_u8", "rt_key_eq_u8"],
            MirType::Int { bits: 32, .. } => ["rt_key_hash_u32", "rt_key_eq_u32"],
            MirType::Int { bits: 64, .. } => ["rt_key_hash_i64", "rt_key_eq_i64"],
            _ => {
                let message = format!("missing collection key callbacks for {ty:?}");
                return Err(CodegenError::Module(message));
            }
        };
        let mut import = |name, (params, result): (&[Type], Type)| {
            let sig = signature(self.conv, params, &[result]);
            let id = self.module.declare_function(name, Linkage::Import, &sig)?;
            Ok::<_, CodegenError>(id)
        };
        Ok([import(names[0], hash)?, import(names[1], eq)?])
    }
}

fn write_word(bytes: &mut [u8], offset: usize, word: u64) {
    bytes[offset..offset + size_of::<u64>()].copy_from_slice(&word.to_le_bytes());
}

/// A `TypeDesc` without its functions.
pub(crate) fn type_desc_bytes(
    id: u64,
    size: usize,
    align: usize,
    payload_offset: usize,
    flags: TypeFlags,
) -> Vec<u8> {
    let mut bytes = vec![0; size_of::<TypeDesc>()];
    for (offset, word) in [
        (offset_of!(TypeDesc, type_id), id),
        (offset_of!(TypeDesc, size), size as u64),
        (offset_of!(TypeDesc, align), align as u64),
        (offset_of!(TypeDesc, payload_offset), payload_offset as u64),
        (offset_of!(TypeDesc, flags), u64::from(flags.bits())),
    ] {
        write_word(&mut bytes, offset, word);
    }
    bytes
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
