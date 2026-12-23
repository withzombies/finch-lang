//! Concrete type normalization, associated-type projection resolution, and
//! `finch_sema::Ty` -> `finch_mir::MirType` monomorphization.

use std::collections::{HashMap, HashSet};

use finch_diagnostics::Span;
use finch_sema::{DefId, HirField, IntKind, Ty, TypeFacts, TypeParamId, WellKnown};

use crate::ir::{
    ClassId, ClassKind, EnumId, EnumVariantDef, FieldDef, MirConst, MirType, OpaqueId, Operand,
    StructId, TraitId,
};

use super::{LowerCtx, codec_errors};

/// Canonical discriminant tags for built-in enums.
pub const OPT_NONE_TAG: u32 = 0;
pub const OPT_SOME_TAG: u32 = 1;
pub const RES_OK_TAG: u32 = 0;
pub const RES_ERR_TAG: u32 = 1;
pub const ORDER_LESS_TAG: u32 = 0;
pub const ORDER_EQUAL_TAG: u32 = 1;
pub const ORDER_GREATER_TAG: u32 = 2;

/// Converts a `finch_sema::IntKind` to its concrete `MirType::Int`.
pub const fn int_kind_to_mir(kind: IntKind) -> MirType {
    MirType::Int {
        bits: kind.bits(),
        signed: kind.is_signed(),
    }
}

pub(super) const fn int_const(kind: IntKind, value: i128) -> Operand {
    Operand::Const(MirConst::Int {
        value,
        bits: kind.bits(),
        signed: kind.is_signed(),
    })
}

impl<'pkg> LowerCtx<'pkg> {
    /// Substitutes generic parameters and `Self`, then normalizes all concrete
    /// associated-type projections (`C.Item`, `A.Iter.Item`, etc.) via `conformances`.
    pub fn resolve_ty(
        &self,
        ty: &Ty,
        subst: &HashMap<TypeParamId, Ty>,
        self_ty: Option<&Ty>,
    ) -> Ty {
        let sub = ty.substitute(subst, self_ty);
        if sub.mentions_assoc_proj() {
            self.normalize_ty(&sub)
        } else {
            sub
        }
    }

    fn normalize_ty(&self, ty: &Ty) -> Ty {
        self.normalize_with_path(ty, &mut HashSet::new())
    }

    /// A wrapper such as Relay<S> can forward S.Iter to the next wrapper.
    /// Only a repeated projection on the *same* receiver is a cycle. Ordinary
    /// nesting does not consume any of the checker's projection budget.
    fn normalize_with_path(&self, ty: &Ty, active: &mut HashSet<Ty>) -> Ty {
        let Ty::AssocProj {
            base,
            trait_def,
            assoc_name,
        } = ty
        else {
            return ty.map_children(|child| self.normalize_with_path(child, active));
        };
        let base = self.normalize_with_path(base, active);
        let projection = Ty::AssocProj {
            base: Box::new(base.clone()),
            trait_def: *trait_def,
            assoc_name: assoc_name.clone(),
        };
        // A recursively growing receiver might never repeat. Bound it just
        // like sema and leave the projection for lower_ty to diagnose.
        if active.len() >= finch_sema::assoc::MAX_PROJECTION_WORK
            || !active.insert(projection.clone())
        {
            return projection;
        }
        let resolved = self.project(&base, *trait_def, assoc_name, active);
        active.remove(&projection);
        resolved.unwrap_or(projection)
    }

    fn project(
        &self,
        base: &Ty,
        trait_def: DefId,
        name: &str,
        active: &mut HashSet<Ty>,
    ) -> Option<Ty> {
        let binding = |protocol| {
            let (conf, subst) = self.find_conformance(base, protocol)?;
            Some(
                conf.assoc_bindings
                    .get(name)?
                    .substitute(&subst, Some(base)),
            )
        };
        if let Some(bound) = binding(trait_def) {
            return Some(self.normalize_with_path(&bound, active));
        }
        // A Cursor's Iter is itself. Sequence and Iterable refer to the
        // same position, even when a generic caller only knows Iterable.
        if matches!(
            WellKnown::from_def_id(trait_def),
            Some(WellKnown::Sequence | WellKnown::Iterable | WellKnown::Cursor)
        ) {
            match name {
                "Iter" if self.is_cursor(base) => return Some(base.clone()),
                "Iter" => {
                    let bound = [WellKnown::Sequence, WellKnown::Iterable]
                        .into_iter()
                        .map(WellKnown::def_id)
                        .filter(|id| *id != trait_def)
                        .find_map(binding)?;
                    return Some(self.normalize_with_path(&bound, active));
                }
                "Item" => {
                    let source = super::iteration::cursor_source(base).unwrap_or(base);
                    if let Some(item) = finch_sema::traits::builtin_iterable_item(source) {
                        return Some(item);
                    }
                    let cursor = self.normalize_with_path(&super::iteration::iter_of(base), active);
                    if &cursor != base && self.is_cursor(&cursor) {
                        let item = Ty::AssocProj {
                            base: Box::new(cursor),
                            trait_def: WellKnown::Cursor.def_id(),
                            assoc_name: "Item".to_owned(),
                        };
                        return Some(self.normalize_with_path(&item, active));
                    }
                }
                _ => {}
            }
        }
        if name == "Record"
            && matches!(base, Ty::Opaque { def, .. } if *def == WellKnown::Decoder.def_id())
        {
            return Some(Ty::well_known_opaque(WellKnown::RecordDecoder, vec![]));
        }
        None
    }

    /// Lowers a concrete (normalized) [`Ty`] into a [`MirType`], registering
    /// monomorphized `StructDef`, `EnumDef`, `ClassDef`, or `OpaqueDef` in `self.module`.
    pub fn lower_ty(&mut self, ty: &Ty) -> MirType {
        match ty {
            Ty::Void => MirType::Void,
            Ty::Bool => MirType::Bool,
            Ty::Int(kind) => int_kind_to_mir(*kind),
            Ty::Float64 => MirType::Float64,
            Ty::String => MirType::String,
            Ty::Array(elem) => MirType::array(self.lower_ty(elem)),
            Ty::Dict(k, v) => {
                let mk = self.lower_key_type(k);
                let mv = self.lower_ty(v);
                MirType::dict(mk, mv)
            }
            Ty::Set(elem) => MirType::set(self.lower_key_type(elem)),
            Ty::Tuple(fields) => {
                let elems = fields.iter().map(|f| self.lower_ty(&f.ty)).collect();
                MirType::Tuple(elems)
            }
            Ty::Never => {
                let eid = self.ensure_enum(WellKnown::Never.def_id(), &[]);
                MirType::Enum(eid)
            }
            Ty::Optional(inner) => {
                let eid = self.ensure_optional_enum(inner);
                MirType::Enum(eid)
            }
            Ty::Result { ok, err } => {
                let eid = self.ensure_result_enum(ok, err);
                MirType::Enum(eid)
            }
            Ty::Struct { def, args } => {
                let sid = self.ensure_struct(*def, args);
                MirType::Struct(sid)
            }
            Ty::Class { def, args } => {
                let cid = self.ensure_class(*def, args);
                MirType::Class(cid)
            }
            Ty::Enum { def, args } => MirType::Enum(self.ensure_enum(*def, args)),
            Ty::Opaque { def, args } => self.lower_opaque_ty(*def, args),
            Ty::Fn {
                params,
                ret,
                is_send,
                ..
            } => {
                let mparams = params.iter().map(|p| self.lower_ty(p)).collect();
                let mret = self.lower_ty(ret);
                MirType::Closure {
                    abi: crate::ClosureAbi::Outcome(None),
                    params: mparams,
                    ret: Box::new(mret),
                    is_send: *is_send,
                }
            }
            Ty::Existential { traits, is_send } => MirType::Existential {
                traits: self
                    .witness_bounds(traits)
                    .into_iter()
                    .map(|d| TraitId::new(d.raw()))
                    .collect(),
                is_send: *is_send,
            },
            // Keep building diagnostics, but never send an unknown layout
            // to codegen as Void. The caller may need a full result slot.
            Ty::Param { .. } | Ty::AssocProj { .. } | Ty::SelfTy | Ty::Infer(_) | Ty::Error => {
                if let Some(source) = super::iteration::cursor_source(ty) {
                    return self.builtin_cursor_layout(source);
                }
                self.emit_internal_error(
                    format!(
                        "cannot determine layout of `{}`",
                        self.package.display_ty(ty)
                    ),
                    Span::DUMMY,
                );
                MirType::Void
            }
        }
    }

    /// Lowers a well-known or external opaque type (`Range`, `ClosedRange`, `Utf8View`, `Mutex`, `Scope`, ...).
    fn lower_opaque_ty(&mut self, def: DefId, args: &[Ty]) -> MirType {
        if let Some(wk) = WellKnown::from_def_id(def) {
            match wk {
                WellKnown::Range => {
                    let elem = args
                        .first()
                        .map(|t| self.lower_ty(t))
                        .unwrap_or_else(MirType::i64);
                    let sid = self.ensure_range_struct(false, elem);
                    return MirType::Struct(sid);
                }
                WellKnown::ClosedRange => {
                    let elem = args
                        .first()
                        .map(|t| self.lower_ty(t))
                        .unwrap_or_else(MirType::i64);
                    let sid = self.ensure_range_struct(true, elem);
                    return MirType::Struct(sid);
                }
                WellKnown::Utf8View
                | WellKnown::Utf16View
                | WellKnown::Utf32View
                | WellKnown::ScalarView => {
                    let sid = self.ensure_string_view_struct();
                    return MirType::Struct(sid);
                }
                WellKnown::UnicodeScalar => return MirType::u32(),
                WellKnown::Stream => {
                    let elem = args
                        .first()
                        .map(|t| self.lower_ty(t))
                        .unwrap_or(MirType::Void);
                    return MirType::stream(elem);
                }
                WellKnown::Hasher => {
                    let cid = self.ensure_hasher_class();
                    return MirType::Class(cid);
                }
                WellKnown::Mutex => {
                    let elem = args
                        .first()
                        .map(|t| self.lower_ty(t))
                        .unwrap_or(MirType::Void);
                    let cid = self.ensure_mutex_box_class(elem);
                    return MirType::Class(cid);
                }
                _ => {}
            }
        }
        let oid = self.ensure_opaque(def, args);
        MirType::OpaqueHandle(oid)
    }

    /// Ensures a concrete `Range<T>` or `ClosedRange<T>` 2-field value struct `{ lower, upper }`.
    pub fn ensure_range_struct(&mut self, inclusive: bool, elem_ty: MirType) -> StructId {
        let key = (inclusive, elem_ty.clone());
        if let Some(&sid) = self.range_struct_cache.get(&key) {
            return sid;
        }
        let name = if inclusive {
            "ClosedRange".to_string()
        } else {
            "Range".to_string()
        };
        let is_send = elem_ty.is_send(&self.module);
        let sid = self.module.add_struct(
            name,
            vec![
                FieldDef::immutable("lower", elem_ty.clone()),
                FieldDef::immutable("upper", elem_ty),
            ],
            is_send,
            false,
            false,
            Span::DUMMY,
        );
        self.range_struct_cache.insert(key, sid);
        sid
    }

    /// Ensures the 1-field `{ str: String }` struct backing `Utf8View` / `ScalarView`.
    pub fn ensure_string_view_struct(&mut self) -> StructId {
        if let Some(sid) = self.string_view_struct {
            return sid;
        }
        let sid = self.module.add_struct(
            "StringView",
            vec![FieldDef::immutable("str", MirType::String)],
            true,
            false,
            false,
            Span::DUMMY,
        );
        self.string_view_struct = Some(sid);
        sid
    }

    /// Ensures the compiler-known `RangeCursor` class (`ClassKind::RangeCursor`) so
    /// `run_cursor_sroa` can scalar-replace direct range loops with zero heap allocation.
    pub fn ensure_range_cursor_class(&mut self, inclusive: bool) -> ClassId {
        if let Some(&cid) = self.range_cursor_class.get(&inclusive) {
            return cid;
        }
        let name = if inclusive {
            "ClosedRangeCursor"
        } else {
            "RangeCursor"
        };
        let cid = self.module.add_class(
            name,
            vec![
                FieldDef::mutable("index", MirType::i64()),
                FieldDef::immutable("bound", MirType::i64()),
                FieldDef::mutable("available", MirType::Bool),
            ],
            false,
            false,
            false,
            false,
            ClassKind::RangeCursor { inclusive },
            Span::DUMMY,
        );
        self.range_cursor_class.insert(inclusive, cid);
        cid
    }

    /// Ensures the compiler-known `ArrayCursor<T>` class (`ClassKind::ArrayCursor`) so
    /// `run_cursor_sroa` can scalar-replace direct array loops while preserving snapshot ARC.
    pub fn ensure_array_cursor_class(&mut self, elem_ty: MirType) -> ClassId {
        if let Some(&cid) = self.array_cursor_class.get(&elem_ty) {
            return cid;
        }
        let arr_ty = MirType::array(elem_ty.clone());
        let cid = self.module.add_class(
            "ArrayCursor",
            vec![
                FieldDef::immutable("snapshot", arr_ty),
                FieldDef::mutable("index", MirType::i64()),
                FieldDef::immutable("len", MirType::i64()),
            ],
            false,
            false,
            false,
            false,
            ClassKind::ArrayCursor {
                elem_ty: elem_ty.clone(),
            },
            Span::DUMMY,
        );
        self.array_cursor_class.insert(elem_ty, cid);
        cid
    }

    /// Ensures a one-field task-local cell for a shared mutable `var`.
    pub fn ensure_mutable_box_class(&mut self, inner_ty: MirType) -> ClassId {
        if let Some(&cid) = self.mutable_box_class.get(&inner_ty) {
            return cid;
        }
        let reaches_cycle = inner_ty.reaches_cycle(&self.module);
        let cid = self.module.add_class(
            "MutableBox",
            vec![FieldDef::mutable("value", inner_ty.clone())],
            false,
            false,
            reaches_cycle,
            false,
            ClassKind::ClosureEnv,
            Span::DUMMY,
        );
        self.mutable_box_class.insert(inner_ty, cid);
        cid
    }

    /// Ensures a 2-field `MutexBox<T> { lock: RawPtr, value: T }` class (`is_send = true`)
    /// pairing a live `RtMutex` lock pointer with the mutex-owned value payload.
    pub fn ensure_mutex_box_class(&mut self, inner_ty: MirType) -> ClassId {
        if let Some(&cid) = self.mutex_box_class.get(&inner_ty) {
            return cid;
        }
        let cid = self.module.add_class(
            "MutexBox",
            vec![
                FieldDef::immutable("lock", MirType::RawPtr),
                FieldDef::mutable("value", inner_ty.clone()),
            ],
            false,
            false,
            inner_ty.reaches_cycle(&self.module),
            true,
            ClassKind::MutexStorage,
            Span::DUMMY,
        );
        self.mutex_box_class.insert(inner_ty, cid);
        cid
    }

    /// Ensures the 1-field `Hasher { var state: UInt64 }` mutable class backing `WellKnown::Hasher`.
    pub fn ensure_hasher_class(&mut self) -> ClassId {
        if let Some(cid) = self.hasher_class {
            return cid;
        }
        let cid = self.module.add_class(
            "Hasher",
            vec![FieldDef::mutable("state", MirType::u64())],
            false,
            false,
            false,
            false,
            ClassKind::User,
            Span::DUMMY,
        );
        self.hasher_class = Some(cid);
        cid
    }

    /// The connection stream owns its listener through an ARC field.
    /// The accept thunk receives a borrowed handle for each pull.
    pub fn ensure_listener_box_class(&mut self) -> ClassId {
        if let Some(cid) = self.listener_box_class {
            return cid;
        }
        let listener = self.ensure_opaque(WellKnown::Listener.def_id(), &[]);
        let cid = self.module.add_class(
            "ListenerBox",
            vec![FieldDef::immutable(
                "listener",
                MirType::OpaqueHandle(listener),
            )],
            false,
            false,
            false,
            true,
            ClassKind::User,
            Span::DUMMY,
        );
        self.listener_box_class = Some(cid);
        cid
    }

    /// Ensures the task-local ARC-managed `StreamCursor` opaque handle definition.
    pub fn ensure_stream_cursor_opaque(&mut self) -> OpaqueId {
        if let Some(oid) = self.stream_cursor_opaque {
            return oid;
        }
        let oid =
            self.module
                .add_opaque("StreamCursor".to_string(), true, false, false, false, false);
        self.stream_cursor_opaque = Some(oid);
        oid
    }

    /// Ensures the ARC-managed `Pool` opaque handle definition.
    pub fn ensure_pool_opaque(&mut self) -> OpaqueId {
        if let Some(oid) = self.pool_opaque {
            return oid;
        }
        let oid = self.ensure_opaque(WellKnown::Pool.def_id(), &[]);
        self.pool_opaque = Some(oid);
        oid
    }

    /// Ensures a `ClassKind::ClosureEnv` layout matching `AllocClosure`'s capture types.
    pub fn ensure_closure_env_class(&mut self, cap_tys: &[MirType]) -> ClassId {
        let key = cap_tys.to_vec();
        if let Some(&cid) = self.closure_env_class.get(&key) {
            return cid;
        }
        let fields: Vec<FieldDef> = cap_tys
            .iter()
            .enumerate()
            .map(|(i, ty)| FieldDef::immutable(format!("cap{i}"), ty.clone()))
            .collect();
        let reaches_cycle = cap_tys.iter().any(|t| t.reaches_cycle(&self.module));
        let cid = self.module.add_class(
            format!("ClosureEnv_{}", self.closure_env_class.len()),
            fields,
            false,
            false,
            reaches_cycle,
            false,
            ClassKind::ClosureEnv,
            Span::DUMMY,
        );
        self.closure_env_class.insert(key, cid);
        cid
    }

    pub fn ensure_optional_enum(&mut self, inner: &Ty) -> EnumId {
        self.ensure_enum(WellKnown::Optional.def_id(), std::slice::from_ref(inner))
    }

    /// The optional layout for a type known only in MIR, such as a mutable
    /// capture cell or the element of a lowered collection.
    pub(super) fn ensure_optional_mir(&mut self, ty: &MirType) -> EnumId {
        if let Some(&id) = self.optional_mir.get(ty) {
            return id;
        }
        let id = self.module.add_enum(
            format!("Optional<Stored_{}>", self.optional_mir.len()),
            vec![
                EnumVariantDef::new(OPT_NONE_TAG, "none", Vec::new()),
                EnumVariantDef::new(OPT_SOME_TAG, "some", vec![ty.clone()]),
            ],
            false,
            false,
            ty.reaches_cycle(&self.module),
            Span::DUMMY,
        );
        self.optional_mir.insert(ty.clone(), id);
        id
    }

    pub fn ensure_result_enum(&mut self, ok: &Ty, err: &Ty) -> EnumId {
        self.specialize_enum(WellKnown::Result.def_id(), vec![ok.clone(), err.clone()])
    }

    // The source annotation can be small while concrete arguments make
    // its expansion enormous. Check before materializing that substitution.
    fn lower_field_ty(
        &mut self,
        field: &Ty,
        owner: &Ty,
        subst: &HashMap<TypeParamId, Ty>,
        span: Span,
    ) -> MirType {
        if !field.fits_expansion(Some(subst), Some(owner)) {
            self.diagnostics.emit(finch_sema::ty::expansion_error(span));
            return MirType::Void;
        }
        let concrete = self.resolve_ty(field, subst, Some(owner));
        self.lower_ty(&concrete)
    }

    fn lower_fields(&mut self, fields: &[HirField], owner: &Ty) -> Vec<FieldDef> {
        let subst = self.build_owner_subst(owner);
        fields
            .iter()
            .map(|field| {
                let ty = self.lower_field_ty(&field.ty, owner, &subst, field.span);
                if field.is_weak {
                    FieldDef::weak(field.name.clone(), ty)
                } else if field.is_var {
                    FieldDef::mutable(field.name.clone(), ty)
                } else {
                    FieldDef::immutable(field.name.clone(), ty)
                }
                .with_span(field.span)
            })
            .collect()
    }

    /// Ensures a monomorphized user `struct` definition.
    pub fn ensure_struct(&mut self, def: DefId, args: &[Ty]) -> StructId {
        let key = (def, args.to_vec());
        if let Some(&sid) = self.struct_cache.get(&key) {
            return sid;
        }
        let facts = self
            .package
            .type_facts
            .get(&def)
            .cloned()
            .unwrap_or_default();
        let owner = Ty::Struct {
            def,
            args: args.to_vec(),
        };
        let display_name = self.package.display_ty(&owner);
        let span = self.structs.get(&def).map_or(Span::DUMMY, |s| s.span);

        // Phase 1: insert placeholder to break recursive type cycles.
        let sid = self.module.add_struct(
            display_name,
            Vec::new(),
            facts.is_send,
            facts.can_cycle,
            facts.reaches_cycle,
            span,
        );
        self.struct_cache.insert(key, sid);

        // Phase 2: populate concrete fields.
        if let Some(hs) = self.structs.get(&def).copied() {
            let fields = self.lower_fields(&hs.fields, &owner);
            let cond_send = self.compute_concrete_send(&facts, args, &fields);
            let reaches_cycle =
                facts.reaches_cycle || fields.iter().any(|f| f.ty.reaches_cycle(&self.module));
            let sdef = &mut self.module.structs[sid.index()];
            sdef.fields = fields;
            sdef.is_send = cond_send;
            sdef.reaches_cycle = reaches_cycle;
        }
        sid
    }

    /// Prelude and source-defined enums share one declaration and layout path.
    pub fn ensure_enum(&mut self, def: DefId, args: &[Ty]) -> EnumId {
        self.specialize_enum(def, args.to_vec())
    }

    fn specialize_enum(&mut self, def: DefId, args: Vec<Ty>) -> EnumId {
        let key = (def, args);
        if let Some(&eid) = self.enum_cache.get(&key) {
            return eid;
        }

        let ty = Ty::Enum {
            def,
            args: key.1.clone(),
        };
        let decl = self.enums.get(&def).copied();
        let span = decl.map_or(Span::DUMMY, |e| e.span);
        let facts = self.package.type_facts.get(&def);
        let eid = self.module.add_enum(
            self.package.display_ty(&ty),
            Vec::new(),
            facts.is_some_and(|f| f.is_send),
            facts.is_some_and(|f| f.can_cycle),
            facts.is_some_and(|f| f.reaches_cycle),
            span,
        );
        // A payload can refer back to this specialization through a collection.
        let arity = key.1.len();
        self.enum_cache.insert(key, eid);
        let Some(decl) = decl else {
            self.emit_internal_error(
                format!(
                    "missing enum declaration for {}",
                    self.package.def_name(def)
                ),
                span,
            );
            return eid;
        };
        if decl.generics.len() != arity {
            self.emit_internal_error(
                format!(
                    "expected {} type arguments for {}, found {arity}",
                    decl.generics.len(),
                    decl.name
                ),
                span,
            );
            return eid;
        }

        let subst = self.build_owner_subst(&ty);
        let variants: Vec<_> = decl
            .cases
            .iter()
            .map(|case| {
                let fields = case
                    .payload
                    .iter()
                    .map(|field| self.lower_field_ty(field, &ty, &subst, case.span))
                    .chain(codec_errors::place(def, &case.name))
                    .collect();
                EnumVariantDef {
                    tag: case.tag,
                    name: case.name.clone(),
                    fields,
                    span: case.span,
                }
            })
            .collect();
        let mut fields = variants.iter().flat_map(|v| &v.fields);
        let send = fields.clone().all(|t| t.is_send(&self.module));
        let cyclic = fields.any(|t| t.reaches_cycle(&self.module));
        let layout = &mut self.module.enums[eid.index()];
        layout.is_send &= send;
        layout.reaches_cycle |= cyclic;
        layout.variants = variants;
        if def == WellKnown::DecodeError.def_id() {
            layout.beside_tag = Some(codec_errors::PLACE);
        }
        eid
    }

    /// Guessing a tag when a required case is missing can construct the wrong
    /// payload layout. Fail lowering at the call instead.
    pub(super) fn required_tag(&mut self, id: EnumId, case: &str, span: Span) -> Option<u32> {
        let decl = self.module.enum_def(id);
        if let Some(variant) = decl.and_then(|e| e.variants.iter().find(|v| v.name == case)) {
            return Some(variant.tag);
        }
        let name = decl.map_or("enum", |e| e.name.as_str());
        self.emit_internal_error(format!("missing required case `{name}.{case}`"), span);
        None
    }

    /// No source call selects a destructor. Check its applicability once
    /// for this concrete class, including the conditions on nested arguments.
    fn drop_method(&self, receiver: &Ty) -> Option<DefId> {
        let conf = self.implicit_conformance(receiver, WellKnown::Drop.def_id())?;
        self.implementation(conf, WellKnown::DropMethod.def_id())
    }

    pub(super) fn implicit_conformance(
        &self,
        receiver: &Ty,
        requirement: DefId,
    ) -> Option<&'pkg finch_sema::HirConformance> {
        self.conformances_for(requirement).find_map(|conf| {
            finch_sema::traits::match_applicable_conformance(
                conf,
                receiver,
                |ty, bound| self.concrete_bound(&self.normalize_ty(ty), bound),
                |left, right| self.normalize_ty(left) == self.normalize_ty(right),
            )
            .map(|_| conf)
        })
    }

    pub(super) fn concrete_bound(&self, ty: &Ty, bound: DefId) -> bool {
        if bound == WellKnown::Send.def_id() {
            return self.is_ty_send(ty);
        }
        if let Ty::Existential { traits, .. } = ty
            && self.witness_bounds(traits).contains(&bound)
        {
            return self.package.erased_impl_bounds.contains(&bound);
        }
        if let Some(wk) = WellKnown::from_def_id(bound)
            && finch_sema::traits::satisfies_builtin_trait(ty, wk, |ty, bound| {
                self.concrete_bound(ty, bound)
            })
        {
            return true;
        }
        self.implicit_conformance(ty, bound).is_some()
    }

    /// Ensures a monomorphized reference-counted `class` definition, wiring `Drop.drop` if present.
    pub fn ensure_class(&mut self, def: DefId, args: &[Ty]) -> ClassId {
        let key = (def, args.to_vec());
        if let Some(&cid) = self.class_cache.get(&key) {
            return cid;
        }
        let facts = self
            .package
            .type_facts
            .get(&def)
            .cloned()
            .unwrap_or_default();
        let self_ty = Ty::Class {
            def,
            args: args.to_vec(),
        };
        let display_name = self.package.display_ty(&self_ty);
        let drop_method = self.drop_method(&self_ty);
        let span = self.classes.get(&def).map_or(Span::DUMMY, |c| c.span);

        // Phase 1: insert placeholder to break recursive class cycles.
        let cid = self.module.add_class(
            display_name,
            Vec::new(),
            drop_method.is_some(),
            facts.can_cycle,
            facts.reaches_cycle,
            facts.is_send || self.classes.get(&def).is_some_and(|c| c.is_actor),
            if self.classes.get(&def).is_some_and(|c| c.is_actor) {
                ClassKind::Actor
            } else {
                ClassKind::User
            },
            span,
        );
        self.class_cache.insert(key, cid);

        // The outermost class drains the stack. Nested requests need only
        // the already registered ID and Send / cycle / Drop flags.
        if let Some(work) = &mut self.pending_classes {
            work.push((cid, self_ty.clone()));
        } else {
            self.pending_classes = Some(vec![(cid, self_ty.clone())]);
            while let Some((id, owner)) = self.pending_classes.as_mut().and_then(Vec::pop) {
                if let Ty::Class { def, .. } = &owner
                    && let Some(class) = self.classes.get(def).copied()
                {
                    let fields = self.lower_fields(&class.fields, &owner);
                    self.module.classes[id.index()].fields = fields;
                }
            }
            self.pending_classes = None;
        }

        // Phase 3: enqueue `Drop.drop` method if this class implements `Drop`.
        if let Some(drop_mdef) = drop_method {
            let drop_fid = self.request_function(drop_mdef, Some(self_ty), Vec::new());
            let cdef = &mut self.module.classes[cid.index()];
            cdef.drop_fn = Some(drop_fid);
        }

        cid
    }

    /// Ensures an opaque runtime/FFI handle definition in `self.module.opaques`.
    pub fn ensure_opaque(&mut self, def: DefId, args: &[Ty]) -> OpaqueId {
        let key = (def, args.to_vec());
        if let Some(&oid) = self.opaque_cache.get(&key) {
            return oid;
        }
        let facts = self
            .package
            .type_facts
            .get(&def)
            .cloned()
            .unwrap_or_default();
        let display_name = self.package.display_ty(&Ty::Opaque {
            def,
            args: args.to_vec(),
        });

        // Runtime handles: `Scope` is stack/region-scoped (not ARC-managed by user code;
        // managed explicitly by `rt_scope_begin`/`rt_scope_end`); `Atomic`/`Mutex`/`Semaphore`/
        // `Service`/`Socket`/`File`/`Reader`/`Channel`/`Cancellation` are heap handles.
        let (needs_arc, is_send, has_drop) = match WellKnown::from_def_id(def) {
            Some(WellKnown::Scope) => (false, false, false),
            Some(
                WellKnown::Atomic
                | WellKnown::Semaphore
                | WellKnown::Service
                | WellKnown::Cancellation
                | WellKnown::Pool,
            ) => (true, true, false),
            Some(WellKnown::Mutex) => (false, true, false),
            Some(WellKnown::Channel) => (false, true, false),
            Some(WellKnown::Feeder) => {
                let elem_send = args.first().is_none_or(|t| self.is_ty_send(t));
                (true, elem_send, false)
            }
            Some(WellKnown::Socket | WellKnown::Listener | WellKnown::UdpSocket) => {
                (true, true, true)
            }
            Some(WellKnown::File | WellKnown::Reader) => (true, false, true),
            Some(WellKnown::Hasher) => (false, false, false),
            _ => (false, facts.is_send, facts.has_drop),
        };

        let rust_descriptor = self.package.rust_descriptors.get(&def);
        let oid = self.module.add_opaque(
            display_name,
            needs_arc || rust_descriptor.is_some(),
            is_send,
            facts.can_cycle,
            facts.reaches_cycle,
            has_drop,
        );
        self.module.opaques[oid.index()].rust_descriptor = rust_descriptor.cloned();
        self.module.opaques[oid.index()].is_storage = def == WellKnown::Atomic.def_id();
        self.opaque_cache.insert(key, oid);
        oid
    }

    fn compute_concrete_send(&self, facts: &TypeFacts, args: &[Ty], fields: &[FieldDef]) -> bool {
        if !facts.is_send {
            return false;
        }
        for &idx in &facts.send_conditional_params {
            if let Some(arg_ty) = args.get(idx)
                && !self.is_ty_send(arg_ty)
            {
                return false;
            }
        }
        fields
            .iter()
            .all(|f| f.is_weak || f.ty.is_send(&self.module))
    }

    /// Quick semantic check whether a concrete `Ty` is `Send`.
    pub fn is_ty_send(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Void | Ty::Never | Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => true,
            Ty::Array(t) | Ty::Set(t) | Ty::Optional(t) => self.is_ty_send(t),
            Ty::Dict(k, v) => self.is_ty_send(k) && self.is_ty_send(v),
            Ty::Result { ok, err } => self.is_ty_send(ok) && self.is_ty_send(err),
            Ty::Tuple(fs) => fs.iter().all(|f| self.is_ty_send(&f.ty)),
            Ty::Existential { is_send, .. } | Ty::Fn { is_send, .. } => *is_send,
            Ty::Struct { def, args }
            | Ty::Enum { def, args }
            | Ty::Class { def, args }
            | Ty::Opaque { def, args } => {
                if let Some(facts) = self.package.type_facts.get(def) {
                    if !facts.is_send {
                        return false;
                    }
                    for &idx in &facts.send_conditional_params {
                        if let Some(a) = args.get(idx)
                            && !self.is_ty_send(a)
                        {
                            return false;
                        }
                    }
                    true
                } else {
                    !matches!(ty, Ty::Class { .. })
                }
            }
            _ => false,
        }
    }

    /// Produces a safe placeholder constant operand for scalar/buffer types.
    pub fn default_const_operand(&self, ty: &MirType) -> Operand {
        match ty {
            MirType::Void => Operand::const_void(),
            MirType::Bool => Operand::const_bool(false),
            MirType::Int { bits, signed } => Operand::Const(MirConst::Int {
                value: 0,
                bits: *bits,
                signed: *signed,
            }),
            MirType::Float64 => Operand::Const(MirConst::Float64(0)),
            MirType::String | MirType::Array(_) | MirType::Dict(_, _) | MirType::Set(_) => {
                Operand::empty(ty.clone())
            }
            MirType::RawPtr
            | MirType::OpaqueHandle(_)
            | MirType::Stream(_)
            | MirType::FnPtr { .. } => Operand::NULL,
            _ => Operand::NULL,
        }
    }
}
