//! Concrete machine layouts, field offsets, enum tag/union geometry, and
//! scalar lane decomposition for MIR types on 64-bit Finch targets.

mod packing;

pub(crate) use packing::{Packing, TaggedUnion};
use std::collections::HashMap;

use cranelift_codegen::ir::types;
use finch_abi::{
    ExistentialBox, OBJ_HEADER_ALIGN, OBJ_HEADER_SIZE, REGISTER_PAYLOAD_MAX_BYTES,
    aligned_payload_offset,
};
use finch_mir::{ClassId, EnumId, MirModule, MirType, StructId};

/// Round a known layout up to a power of two. Use `checked_align_up`
/// when the offset or alignment can still be invalid.
#[inline]
#[cfg_attr(kani, kani::requires(align.is_power_of_two() && offset <= usize::MAX - (align - 1)))]
#[cfg_attr(kani, kani::ensures(|end| *end >= offset && *end - offset < align && *end & (align - 1) == 0))]
pub const fn align_up(offset: usize, align: usize) -> usize {
    finch_abi::aligned_payload_offset(offset, align)
}

/// Checked alignment-rounding helper returning `None` if `align` is not a
/// non-zero power of two or if rounding `offset` up would overflow `usize`.
#[inline]
pub const fn checked_align_up(offset: usize, align: usize) -> Option<usize> {
    if align == 0 || !align.is_power_of_two() {
        return None;
    }
    match offset.checked_add(align - 1) {
        Some(_) => Some(align_up(offset, align)),
        None => None,
    }
}

/// Pointer width in bytes on all supported Finch targets (macOS arm64, Linux arm64, Linux x64).
pub const PTR_SIZE: usize = 8;
/// Pointer alignment in bytes on all supported Finch targets.
pub const PTR_ALIGN: usize = 8;
/// Cranelift IR scalar type for pointers / heap handles on 64-bit targets.
pub const PTR_CLIF_TYPE: types::Type = types::I64;

/// Byte offset and layout of a single struct, tuple, enum-variant, or class field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldLayout {
    /// Byte offset from the start of the enclosing aggregate (or from the start
    /// of the class payload for [`ClassLayout::fields`]).
    pub offset: usize,
    /// Concrete field type.
    pub ty: MirType,
    /// Size in bytes of this field.
    pub size: usize,
    /// Alignment in bytes of this field.
    pub align: usize,
    /// `true` if this field is a `weak var` class property (stored as `*mut WeakControlBlock`).
    pub is_weak: bool,
}

/// Concrete layout of a `struct` or `tuple`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructLayout {
    /// Total byte size, rounded up to `align`.
    pub size: usize,
    /// Required alignment in bytes (non-zero power of two).
    pub align: usize,
    /// Per-field byte offsets and metadata in declaration order.
    pub fields: Vec<FieldLayout>,
}

/// Concrete layout of one variant of a tagged `enum`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumVariantLayout {
    /// Discriminant tag value.
    pub tag: u32,
    /// Payload field offsets relative to the start of the entire enum value.
    pub fields: Vec<FieldLayout>,
    /// End byte offset of this variant's payload relative to the enum start.
    pub end_offset: usize,
}

/// Concrete layout of a tagged `enum` (`[tag: u32][padding][payload union]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumLayout {
    /// Total byte size, rounded up to `align` (`0` for empty `Never`).
    pub size: usize,
    /// Required alignment in bytes.
    pub align: usize,
    /// Byte offset of the `u32` tag (`0` when `has_tag`).
    pub tag_offset: usize,
    /// Whether this enum has a discriminant tag (`false` for 0-variant `Never`).
    pub has_tag: bool,
    /// Byte offset where variant payload unions begin.
    pub payload_offset: usize,
    /// Per-variant layouts in declaration order.
    pub variants: Vec<EnumVariantLayout>,
}

impl EnumLayout {
    /// Looks up the layout for discriminant `tag`.
    pub fn variant_by_tag(&self, tag: u32) -> Option<&EnumVariantLayout> {
        self.variants.iter().find(|v| v.tag == tag)
    }
}

/// Concrete heap allocation layout for a reference-counted `class`.
///
/// Memory layout: `[ObjHeader (16 bytes)][padding][field 0][field 1]...`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassLayout {
    /// Total allocation size in bytes (including `ObjHeader`), rounded up to `alloc_align`.
    pub alloc_size: usize,
    /// Required allocation alignment (`>= OBJ_HEADER_ALIGN`).
    pub alloc_align: usize,
    /// Byte offset from `ObjHeader` base (offset 0) to payload byte 0.
    pub payload_offset: usize,
    /// Payload size in bytes (excluding `ObjHeader` and pre-payload padding).
    pub payload_size: usize,
    /// Payload alignment in bytes.
    pub payload_align: usize,
    /// Per-field layouts with `offset` measured **relative to `payload` byte 0**.
    ///
    /// To compute the offset from `*mut ObjHeader`, add `self.payload_offset`.
    pub fields: Vec<FieldLayout>,
}

impl ClassLayout {
    /// Byte offset of `field_index` relative to the object header pointer (`*mut ObjHeader`).
    pub fn field_offset_from_obj(&self, field_index: usize) -> Option<usize> {
        self.fields
            .get(field_index)
            .map(|f| self.payload_offset + f.offset)
    }

    /// Byte offset of `field_index` relative to the payload pointer (`*mut u8`).
    pub fn field_offset_from_payload(&self, field_index: usize) -> Option<usize> {
        self.fields.get(field_index).map(|f| f.offset)
    }
}

/// Storage representation chosen for a [`MirType`] in local slots and registers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageRepr {
    /// Zero-sized value (`Void`, empty `Never`, zero-sized struct/tuple).
    ZeroSized,
    /// Single Cranelift SSA scalar (`I8`, `I16`, `I32`, `I64`, `F64`).
    Scalar(types::Type),
    /// Aggregate stored in a stack slot (or copied by byte chunks).
    Memory {
        /// Total byte size.
        size: usize,
        /// Required alignment.
        align: usize,
    },
}

/// Concrete machine layout of any [`MirType`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeLayout {
    /// Total byte size.
    pub size: usize,
    /// Required alignment in bytes (non-zero power of two).
    pub align: usize,
    /// Preferred storage representation.
    pub repr: StorageRepr,
    /// Scalar lane types when the value can be passed/returned in registers
    /// (`<= REGISTER_PAYLOAD_MAX_BYTES` and flattened cleanly into `<= 2` scalar lanes).
    pub scalar_lanes: Vec<types::Type>,
}

impl TypeLayout {
    /// Returns `true` if this value has zero size.
    pub const fn is_zero_sized(&self) -> bool {
        self.size == 0
    }

    /// The register type of this value, unless it is empty or an aggregate.
    pub const fn scalar(&self) -> Option<types::Type> {
        match self.repr {
            StorageRepr::Scalar(ty) => Some(ty),
            StorageRepr::ZeroSized | StorageRepr::Memory { .. } => None,
        }
    }

    /// How a function receives this value: in a register, by address or,
    /// if it is empty, not at all.
    pub const fn parameter(&self) -> Option<types::Type> {
        match self.repr {
            StorageRepr::ZeroSized => None,
            StorageRepr::Scalar(ty) => Some(ty),
            StorageRepr::Memory { .. } => Some(PTR_CLIF_TYPE),
        }
    }

    /// Returns `true` if this value fits in direct register lanes (`<= REGISTER_PAYLOAD_MAX_BYTES`).
    pub fn fits_in_registers(&self) -> bool {
        self.size <= REGISTER_PAYLOAD_MAX_BYTES && self.scalar_lanes.len() <= 2
    }
}

/// Cached concrete machine layouts for all nominal types in a [`MirModule`].
#[derive(Debug, Default)]
pub struct LayoutCache {
    structs: HashMap<StructId, StructLayout>,
    enums: HashMap<EnumId, EnumLayout>,
    classes: HashMap<ClassId, ClassLayout>,
}

impl LayoutCache {
    /// Computes and caches layouts for every `struct`, `enum`, and `class` in `module`.
    pub fn build(module: &MirModule) -> Self {
        let mut cache = Self::default();
        for s in &module.structs {
            let _ = cache.struct_layout(module, s.id);
        }
        for e in &module.enums {
            let _ = cache.enum_layout(module, e.id);
        }
        for c in &module.classes {
            let _ = cache.class_layout(module, c.id);
        }
        cache
    }

    /// Returns the Cranelift scalar type for a primitive/handle `MirType`, or `None` for composites/void.
    pub fn scalar_clif_type(ty: &MirType) -> Option<types::Type> {
        match ty {
            MirType::Bool => Some(types::I8),
            MirType::Int { bits, .. } => match bits {
                8 => Some(types::I8),
                16 => Some(types::I16),
                32 => Some(types::I32),
                64 => Some(types::I64),
                _ => Some(types::I64),
            },
            MirType::Float64 => Some(types::F64),
            MirType::String
            | MirType::Array(_)
            | MirType::Dict(_, _)
            | MirType::Set(_)
            | MirType::Stream(_)
            | MirType::Class(_)
            | MirType::FnPtr { .. }
            | MirType::OpaqueHandle(_)
            | MirType::RawPtr => Some(PTR_CLIF_TYPE),
            MirType::Void
            | MirType::Tuple(_)
            | MirType::Struct(_)
            | MirType::Enum(_)
            | MirType::Closure { .. }
            | MirType::Existential { .. } => None,
        }
    }

    /// Computes the machine [`TypeLayout`] for any [`MirType`].
    pub fn type_layout(&mut self, module: &MirModule, ty: &MirType) -> TypeLayout {
        match ty {
            MirType::Void => TypeLayout {
                size: 0,
                align: 1,
                repr: StorageRepr::ZeroSized,
                scalar_lanes: Vec::new(),
            },
            MirType::Bool => TypeLayout {
                size: 1,
                align: 1,
                repr: StorageRepr::Scalar(types::I8),
                scalar_lanes: vec![types::I8],
            },
            MirType::Int { bits, .. } => {
                let (size, clif_ty) = match bits {
                    8 => (1, types::I8),
                    16 => (2, types::I16),
                    32 => (4, types::I32),
                    _ => (8, types::I64),
                };
                TypeLayout {
                    size,
                    align: size,
                    repr: StorageRepr::Scalar(clif_ty),
                    scalar_lanes: vec![clif_ty],
                }
            }
            MirType::Float64 => TypeLayout {
                size: 8,
                align: 8,
                repr: StorageRepr::Scalar(types::F64),
                scalar_lanes: vec![types::F64],
            },
            MirType::String
            | MirType::Array(_)
            | MirType::Dict(_, _)
            | MirType::Set(_)
            | MirType::Stream(_)
            | MirType::Class(_)
            | MirType::FnPtr { .. }
            | MirType::OpaqueHandle(_)
            | MirType::RawPtr => TypeLayout {
                size: PTR_SIZE,
                align: PTR_ALIGN,
                repr: StorageRepr::Scalar(PTR_CLIF_TYPE),
                scalar_lanes: vec![PTR_CLIF_TYPE],
            },
            MirType::Closure { .. } => TypeLayout {
                size: 2 * PTR_SIZE,
                align: PTR_ALIGN,
                repr: StorageRepr::Memory {
                    size: 2 * PTR_SIZE,
                    align: PTR_ALIGN,
                },
                scalar_lanes: vec![PTR_CLIF_TYPE, PTR_CLIF_TYPE],
            },
            MirType::Existential { .. } => {
                let size = core::mem::size_of::<ExistentialBox>();
                let align = core::mem::align_of::<ExistentialBox>();
                TypeLayout {
                    size,
                    align,
                    repr: StorageRepr::Memory { size, align },
                    scalar_lanes: vec![PTR_CLIF_TYPE, PTR_CLIF_TYPE],
                }
            }
            MirType::Tuple(elems) => {
                let layout = self.tuple_layout(module, elems);
                self.composite_type_layout(layout.size, layout.align)
            }
            MirType::Struct(sid) => {
                let layout = self.struct_layout(module, *sid).clone();
                self.composite_type_layout(layout.size, layout.align)
            }
            MirType::Enum(eid) => {
                let layout = self.enum_layout(module, *eid).clone();
                self.composite_type_layout(layout.size, layout.align)
            }
        }
    }

    fn composite_type_layout(&self, size: usize, align: usize) -> TypeLayout {
        if size == 0 {
            return TypeLayout {
                size: 0,
                align: align.max(1),
                repr: StorageRepr::ZeroSized,
                scalar_lanes: Vec::new(),
            };
        }
        let scalar_lanes = if size <= REGISTER_PAYLOAD_MAX_BYTES {
            pack_bytes_into_lanes(size)
        } else {
            Vec::new()
        };
        TypeLayout {
            size,
            align,
            repr: StorageRepr::Memory { size, align },
            scalar_lanes,
        }
    }

    /// Computes field offsets for an anonymous tuple of types.
    pub fn tuple_layout(&mut self, module: &MirModule, elems: &[MirType]) -> StructLayout {
        self.compute_fields_layout(module, elems.iter().map(|ty| (ty, false)))
    }

    fn compute_fields_layout<'a>(
        &mut self,
        module: &MirModule,
        definitions: impl ExactSizeIterator<Item = (&'a MirType, bool)>,
    ) -> StructLayout {
        let mut packing = Packing::at(0);
        let mut fields = Vec::with_capacity(definitions.len());
        for (ty, is_weak) in definitions {
            let fl = self.type_layout(module, ty);
            fields.push(FieldLayout {
                offset: packing.place(fl.size, fl.align),
                ty: ty.clone(),
                size: fl.size,
                align: fl.align,
                is_weak,
            });
        }
        StructLayout {
            size: packing.size(),
            align: packing.align,
            fields,
        }
    }

    /// Computes and caches the layout of `StructId`.
    pub fn struct_layout(&mut self, module: &MirModule, id: StructId) -> &StructLayout {
        if !self.structs.contains_key(&id) {
            let fields = module
                .struct_def(id)
                .map_or(&[][..], |def| def.fields.as_slice());
            let layout =
                self.compute_fields_layout(module, fields.iter().map(|f| (&f.ty, f.is_weak)));
            self.structs.insert(id, layout);
        }
        &self.structs[&id]
    }

    /// Computes and caches the layout of `EnumId`.
    pub fn enum_layout(&mut self, module: &MirModule, id: EnumId) -> &EnumLayout {
        if !self.enums.contains_key(&id) {
            let def = module.enum_def(id);
            let beside_tag = def.and_then(|d| d.beside_tag);
            let variants_def = def.map(|d| d.variants.clone()).unwrap_or_default();

            if variants_def.is_empty() {
                // Empty enum (`Never`): zero-sized, no discriminant tag.
                self.enums.insert(
                    id,
                    EnumLayout {
                        size: 0,
                        align: 1,
                        tag_offset: 0,
                        has_tag: false,
                        payload_offset: 0,
                        variants: Vec::new(),
                    },
                );
            } else {
                // First pass: find max payload alignment across all variants.
                let mut max_payload_align = 1usize;
                type VariantFieldSizes = Vec<(MirType, usize, usize)>;
                let mut variant_field_layouts: Vec<(u32, VariantFieldSizes)> =
                    Vec::with_capacity(variants_def.len());
                for v in &variants_def {
                    let mut v_fields = Vec::with_capacity(v.fields.len());
                    for fty in &v.fields {
                        let fl = self.type_layout(module, fty);
                        max_payload_align = max_payload_align.max(fl.align);
                        v_fields.push((fty.clone(), fl.size, fl.align));
                    }
                    variant_field_layouts.push((v.tag, v_fields));
                }

                let mut union = TaggedUnion::new(max_payload_align);
                let mut variants = Vec::with_capacity(variant_field_layouts.len());
                for (tag, v_fields) in variant_field_layouts {
                    let mut packing = Packing::at(union.payload_offset);
                    let mut fields = Vec::with_capacity(v_fields.len());
                    for (index, (fty, fsize, falign)) in v_fields.into_iter().enumerate() {
                        let beside_tag = (beside_tag == Some(index))
                            .then(|| union.room_beside_tag(fsize, falign))
                            .flatten();
                        fields.push(FieldLayout {
                            offset: beside_tag.unwrap_or_else(|| packing.place(fsize, falign)),
                            ty: fty,
                            size: fsize,
                            align: falign,
                            is_weak: false,
                        });
                    }
                    let end_offset = union.add_variant((!fields.is_empty()).then_some(packing));
                    variants.push(EnumVariantLayout {
                        tag,
                        fields,
                        end_offset,
                    });
                }

                self.enums.insert(
                    id,
                    EnumLayout {
                        size: union.size(),
                        align: union.align,
                        tag_offset: 0,
                        has_tag: true,
                        payload_offset: union.payload_offset,
                        variants,
                    },
                );
            }
        }
        &self.enums[&id]
    }

    /// Computes and caches the heap object layout of `ClassId`.
    ///
    /// Note: `weak var` fields are stored as a single pointer (`*mut WeakControlBlock`,
    /// 8 bytes, 8-byte aligned) regardless of the source-level `Optional<Class>` MIR type.
    pub fn class_layout(&mut self, module: &MirModule, id: ClassId) -> &ClassLayout {
        if !self.classes.contains_key(&id) {
            let def_fields = module
                .class_def(id)
                .map(|d| d.fields.clone())
                .unwrap_or_default();

            let mut packing = Packing::at(0);
            let mut fields = Vec::with_capacity(def_fields.len());
            for f in &def_fields {
                let (fsize, falign) = if f.is_weak {
                    (PTR_SIZE, PTR_ALIGN)
                } else {
                    let fl = self.type_layout(module, &f.ty);
                    (fl.size, fl.align)
                };
                fields.push(FieldLayout {
                    offset: packing.place(fsize, falign),
                    ty: f.ty.clone(),
                    size: fsize,
                    align: falign,
                    is_weak: f.is_weak,
                });
            }

            let payload_size = packing.size();
            let payload_align = packing.align;
            let alloc_align = OBJ_HEADER_ALIGN.max(payload_align);
            let payload_offset = aligned_payload_offset(OBJ_HEADER_SIZE, payload_align);
            let alloc_size = align_up(payload_offset + payload_size, alloc_align);

            self.classes.insert(
                id,
                ClassLayout {
                    alloc_size,
                    alloc_align,
                    payload_offset,
                    payload_size,
                    payload_align,
                    fields,
                },
            );
        }
        &self.classes[&id]
    }

    /// Computes a heap box layout for boxing an arbitrary concrete [`MirType`]
    /// (used for `any Trait` existential payloads and closure environments).
    pub fn boxed_value_layout(&mut self, module: &MirModule, ty: &MirType) -> ClassLayout {
        let fl = self.type_layout(module, ty);
        let payload_align = fl.align.max(1);
        let payload_size = fl.size;
        let alloc_align = OBJ_HEADER_ALIGN.max(payload_align);
        let payload_offset = aligned_payload_offset(OBJ_HEADER_SIZE, payload_align);
        let alloc_size = align_up(payload_offset + payload_size, alloc_align);
        ClassLayout {
            alloc_size,
            alloc_align,
            payload_offset,
            payload_size,
            payload_align,
            fields: vec![FieldLayout {
                offset: 0,
                ty: ty.clone(),
                size: fl.size,
                align: fl.align,
                is_weak: false,
            }],
        }
    }

    /// Computes a heap object layout for a closure capture environment holding `capture_tys`.
    pub fn closure_env_layout(
        &mut self,
        module: &MirModule,
        capture_tys: &[MirType],
    ) -> ClassLayout {
        let sl = self.tuple_layout(module, capture_tys);
        let payload_align = sl.align.max(1);
        let payload_size = sl.size;
        let alloc_align = OBJ_HEADER_ALIGN.max(payload_align);
        let payload_offset = aligned_payload_offset(OBJ_HEADER_SIZE, payload_align);
        let alloc_size = align_up(payload_offset + payload_size, alloc_align);
        ClassLayout {
            alloc_size,
            alloc_align,
            payload_offset,
            payload_size,
            payload_align,
            fields: sl.fields,
        }
    }
}

/// Packs a composite value of `size <= 16` bytes into 1 or 2 integer register lanes.
fn pack_bytes_into_lanes(size: usize) -> Vec<types::Type> {
    if size == 0 {
        Vec::new()
    } else if size <= 8 {
        vec![types::I64]
    } else {
        vec![types::I64, types::I64]
    }
}

/// Returns `true` if `ty` contains any `MirType` slot that owns an ARC heap claim.
pub fn type_has_arc_slots(module: &MirModule, ty: &MirType) -> bool {
    ty.needs_arc(module)
}

#[cfg(test)]
mod tests {
    use finch_abi::{OBJ_HEADER_ALIGN, OBJ_HEADER_SIZE, OUTCOME_HEADER_SIZE, SupportedTarget};
    use finch_diagnostics::Span;
    use finch_mir::{ClassKind, EnumVariantDef, FieldDef, FuncId, MirBuilder, MirModule, MirType};

    use super::*;
    use crate::abi::{FuncAbiMode, compute_func_abi};

    #[test]
    fn layout_align_up_and_checked_overflow_boundaries() {
        for align in [1usize, 2, 4, 8, 16, 64] {
            for offset in [0usize, 1, 2, 3, 7, 8, 15, 16, 17, 63, 64] {
                let aligned = align_up(offset, align);
                assert!(aligned >= offset);
                assert!(aligned - offset < align);
                assert_eq!(aligned % align, 0);
                assert_eq!(align_up(aligned, align), aligned);
                assert_eq!(checked_align_up(offset, align), Some(aligned));
            }
            let max_safe = usize::MAX - (align - 1);
            assert_eq!(
                checked_align_up(max_safe, align),
                Some(align_up(max_safe, align))
            );
            if align > 1 {
                assert_eq!(checked_align_up(max_safe + 1, align), None);
                assert_eq!(checked_align_up(usize::MAX, align), None);
            }
        }
        assert_eq!(checked_align_up(0, 0), None);
        assert_eq!(checked_align_up(0, 3), None);
        assert_eq!(checked_align_up(0, 6), None);
    }

    #[test]
    fn layout_struct_tuple_enum_class_and_three_exit_invariants() {
        let mut module = MirModule::new("layout_unit");

        let sid = module.add_struct(
            "Triple",
            vec![
                FieldDef::immutable("a", MirType::Bool),
                FieldDef::immutable("b", MirType::i32()),
                FieldDef::immutable("c", MirType::i64()),
            ],
            true,
            false,
            false,
            Span::DUMMY,
        );

        let eid = module.add_enum(
            "Choice",
            vec![
                EnumVariantDef::new(0, "empty", vec![]),
                EnumVariantDef::new(1, "pair", vec![MirType::u8(), MirType::i64()]),
                EnumVariantDef::new(2, "triple", vec![MirType::Struct(sid)]),
            ],
            true,
            false,
            false,
            Span::DUMMY,
        );

        let never_id = module.add_enum("Never", vec![], true, false, false, Span::DUMMY);

        let cid = module.add_class(
            "BoxedNode",
            vec![
                FieldDef::immutable("tag", MirType::u8()),
                FieldDef::weak("next", MirType::Enum(eid)),
                FieldDef::immutable("value", MirType::Struct(sid)),
            ],
            false,
            false,
            false,
            false,
            ClassKind::User,
            Span::DUMMY,
        );

        let mut cache = LayoutCache::build(&module);

        // Struct: non-overlapping aligned fields, total_size % align == 0.
        let sl = cache.struct_layout(&module, sid).clone();
        assert_eq!(sl.align, 8);
        assert_eq!(sl.size % sl.align, 0);
        for w in sl.fields.windows(2) {
            assert!(w[0].offset + w[0].size <= w[1].offset);
        }
        for f in &sl.fields {
            assert_eq!(f.offset % f.align, 0);
            assert!(f.offset + f.size <= sl.size);
        }

        // Tuple matches struct layout for identical fields.
        let tl = cache.tuple_layout(&module, &[MirType::Bool, MirType::i32(), MirType::i64()]);
        assert_eq!(tl.size, sl.size);
        assert_eq!(tl.align, sl.align);

        // Tagged enum: tag [0..4) never overlaps payload, payload aligned, total fits all variants.
        let el = cache.enum_layout(&module, eid).clone();
        assert!(el.has_tag);
        assert_eq!(el.tag_offset, 0);
        assert!(el.payload_offset >= 4);
        assert_eq!(el.size % el.align, 0);
        for v in &el.variants {
            assert!(v.end_offset <= el.size);
            for f in &v.fields {
                assert!(f.offset >= el.payload_offset);
                assert_eq!(f.offset % f.align, 0);
                assert!(f.offset + f.size <= v.end_offset);
            }
            for w in v.fields.windows(2) {
                assert!(w[0].offset + w[0].size <= w[1].offset);
            }
        }

        // A small field beside the tag leaves the size and the payload as they were.
        let plain = module.add_enum(
            "Failure",
            vec![EnumVariantDef::new(0, "missing", vec![MirType::String])],
            true,
            false,
            false,
            Span::DUMMY,
        );
        let placed = vec![MirType::String, MirType::u32()];
        let placed = module.add_enum(
            "PlacedFailure",
            vec![EnumVariantDef::new(0, "missing", placed)],
            true,
            false,
            false,
            Span::DUMMY,
        );
        module.enums[placed.index()].beside_tag = Some(1);
        let plain = cache.enum_layout(&module, plain).clone();
        let placed = cache.enum_layout(&module, placed).clone();
        assert_eq!((placed.size, placed.align), (plain.size, plain.align));
        let offsets: Vec<_> = placed.variants[0].fields.iter().map(|f| f.offset).collect();
        assert_eq!(offsets, [plain.payload_offset, 4]);

        // Empty enum `Never` is zero-sized without tag.
        let nl = cache.enum_layout(&module, never_id).clone();
        assert!(!nl.has_tag);
        assert_eq!(nl.size, 0);
        assert_eq!(nl.align, 1);

        // Class: payload starts at or after ObjHeader, weak field is 8-byte pointer.
        let cl = cache.class_layout(&module, cid).clone();
        assert!(cl.payload_offset >= OBJ_HEADER_SIZE);
        assert_eq!(cl.payload_offset % cl.payload_align, 0);
        assert!(cl.alloc_align >= OBJ_HEADER_ALIGN);
        assert_eq!(cl.alloc_size % cl.alloc_align, 0);
        assert!(cl.payload_offset + cl.payload_size <= cl.alloc_size);
        assert!(cl.fields[1].is_weak);
        assert_eq!(cl.fields[1].size, PTR_SIZE);
        assert_eq!(cl.fields[1].align, PTR_ALIGN);
        assert_eq!(
            cl.field_offset_from_obj(0),
            Some(cl.payload_offset + cl.fields[0].offset)
        );

        // Boxed value and closure env layouts.
        let boxed = cache.boxed_value_layout(&module, &MirType::Struct(sid));
        assert!(boxed.payload_offset >= OBJ_HEADER_SIZE);
        assert_eq!(boxed.alloc_size % boxed.alloc_align, 0);

        let env = cache.closure_env_layout(&module, &[MirType::Bool, MirType::i64()]);
        assert!(env.payload_offset >= OBJ_HEADER_SIZE);
        assert_eq!(env.alloc_size % env.alloc_align, 0);

        // ThreeExit OutcomeHeader total buffer size is >= 16, 16-byte aligned, fits ret & err.
        let mut fb = MirBuilder::new_function(
            FuncId::new(0),
            "fallible",
            vec![],
            MirType::Struct(sid),
            Span::DUMMY,
        );
        fb.func_mut().is_cancellable = true;
        fb.func_mut().error_ty = Some(MirType::Enum(eid));
        let fid = module.add_function(fb.finish());
        if let Some(func) = module.function(fid) {
            let abi = compute_func_abi(&module, func, &mut cache, SupportedTarget::MacOsArm64);
            assert_eq!(abi.mode, FuncAbiMode::ThreeExit);
            assert!(abi.outcome_total_size >= OUTCOME_HEADER_SIZE);
            assert_eq!(abi.outcome_total_size % 16, 0);
            assert!(OUTCOME_HEADER_SIZE + abi.ret_size <= abi.outcome_total_size);
            assert!(OUTCOME_HEADER_SIZE + abi.err_size <= abi.outcome_total_size);
        }
    }
}
