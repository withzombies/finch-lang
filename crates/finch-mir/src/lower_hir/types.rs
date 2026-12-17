//! Concrete type normalization, associated-type projection resolution, and
//! `finch_sema::Ty` -> `finch_mir::MirType` monomorphization.

use std::collections::HashMap;

use finch_diagnostics::Span;
use finch_sema::{DefId, IntKind, Ty, TypeFacts, TypeParamId, WellKnown};

use crate::ir::{
    ClassId, ClassKind, EnumId, EnumVariantDef, FieldDef, MirConst, MirType, OpaqueId, Operand,
    StructId, TraitId,
};

use super::LowerCtx;

/// Canonical discriminant tags for built-in 2-variant enums.
pub const OPT_NONE_TAG: u32 = 0;
pub const OPT_SOME_TAG: u32 = 1;
pub const RES_OK_TAG: u32 = 0;
pub const RES_ERR_TAG: u32 = 1;

/// Returns `true` if `concrete` structurally matches a generic pattern `pattern`.
pub fn ty_matches_pattern(pattern: &Ty, concrete: &Ty) -> bool {
    match (pattern, concrete) {
        (Ty::Param { .. }, _) => true,
        (Ty::Void, Ty::Void)
        | (Ty::Never, Ty::Never)
        | (Ty::Bool, Ty::Bool)
        | (Ty::Float64, Ty::Float64)
        | (Ty::String, Ty::String) => true,
        (Ty::Int(a), Ty::Int(b)) => a == b,
        (Ty::Array(a), Ty::Array(b))
        | (Ty::Set(a), Ty::Set(b))
        | (Ty::Optional(a), Ty::Optional(b)) => ty_matches_pattern(a, b),
        (Ty::Dict(k1, v1), Ty::Dict(k2, v2)) => {
            ty_matches_pattern(k1, k2) && ty_matches_pattern(v1, v2)
        }
        (Ty::Result { ok: o1, err: e1 }, Ty::Result { ok: o2, err: e2 }) => {
            ty_matches_pattern(o1, o2) && ty_matches_pattern(e1, e2)
        }
        (Ty::Struct { def: d1, args: a1 }, Ty::Struct { def: d2, args: a2 })
        | (Ty::Class { def: d1, args: a1 }, Ty::Class { def: d2, args: a2 })
        | (Ty::Enum { def: d1, args: a1 }, Ty::Enum { def: d2, args: a2 })
        | (Ty::Opaque { def: d1, args: a1 }, Ty::Opaque { def: d2, args: a2 }) => {
            d1 == d2
                && a1.len() == a2.len()
                && a1.iter().zip(a2).all(|(x, y)| ty_matches_pattern(x, y))
        }
        (Ty::Tuple(a), Ty::Tuple(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|(x, y)| ty_matches_pattern(&x.ty, &y.ty))
        }
        _ => false,
    }
}

/// Extracts a `TypeParamId -> Ty` binding map by matching `pattern` against `concrete`.
pub fn unify_pattern(pattern: &Ty, concrete: &Ty, out: &mut HashMap<TypeParamId, Ty>) {
    match (pattern, concrete) {
        (Ty::Param { id, .. }, _) => {
            out.entry(*id).or_insert_with(|| concrete.clone());
        }
        (Ty::Array(a), Ty::Array(b))
        | (Ty::Set(a), Ty::Set(b))
        | (Ty::Optional(a), Ty::Optional(b)) => unify_pattern(a, b, out),
        (Ty::Dict(k1, v1), Ty::Dict(k2, v2)) => {
            unify_pattern(k1, k2, out);
            unify_pattern(v1, v2, out);
        }
        (Ty::Result { ok: o1, err: e1 }, Ty::Result { ok: o2, err: e2 }) => {
            unify_pattern(o1, o2, out);
            unify_pattern(e1, e2, out);
        }
        (Ty::Struct { args: a1, .. }, Ty::Struct { args: a2, .. })
        | (Ty::Class { args: a1, .. }, Ty::Class { args: a2, .. })
        | (Ty::Enum { args: a1, .. }, Ty::Enum { args: a2, .. })
        | (Ty::Opaque { args: a1, .. }, Ty::Opaque { args: a2, .. }) => {
            for (x, y) in a1.iter().zip(a2) {
                unify_pattern(x, y, out);
            }
        }
        (Ty::Tuple(a), Ty::Tuple(b)) => {
            for (x, y) in a.iter().zip(b) {
                unify_pattern(&x.ty, &y.ty, out);
            }
        }
        (
            Ty::Fn {
                params: p1,
                ret: r1,
                ..
            },
            Ty::Fn {
                params: p2,
                ret: r2,
                ..
            },
        ) => {
            for (x, y) in p1.iter().zip(p2) {
                unify_pattern(x, y, out);
            }
            unify_pattern(r1, r2, out);
        }
        _ => {}
    }
}

/// Converts a `finch_sema::IntKind` to its concrete `MirType::Int`.
pub const fn int_kind_to_mir(kind: IntKind) -> MirType {
    MirType::Int {
        bits: kind.bits(),
        signed: kind.is_signed(),
    }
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
        self.normalize_ty(&sub, 0)
    }

    fn normalize_ty(&self, ty: &Ty, depth: usize) -> Ty {
        if depth > 16 {
            return ty.clone();
        }
        match ty {
            Ty::AssocProj {
                base,
                trait_def,
                assoc_name,
            } => {
                let norm_base = self.normalize_ty(base, depth + 1);
                if let Some(conf) = self.find_conformance(&norm_base, *trait_def)
                    && let Some(bound_ty) = conf.assoc_bindings.get(assoc_name)
                {
                    let mut c_subst = HashMap::new();
                    unify_pattern(&conf.target_ty, &norm_base, &mut c_subst);
                    let instantiated = bound_ty.substitute(&c_subst, Some(&norm_base));
                    return self.normalize_ty(&instantiated, depth + 1);
                }
                // Built-in iterable/cursor associated-type fallbacks.
                let eff_base = match (&norm_base, assoc_name.as_str()) {
                    (
                        Ty::AssocProj {
                            base: iter_base,
                            assoc_name: inner_assoc,
                            ..
                        },
                        "Item",
                    ) if inner_assoc == "Iter" => iter_base.as_ref(),
                    _ => &norm_base,
                };
                match (eff_base, assoc_name.as_str()) {
                    (Ty::Array(elem), "Item") => return (**elem).clone(),
                    (Ty::String, "Item") => return Ty::String,
                    (Ty::Opaque { def, args }, "Item")
                        if *def == WellKnown::Range.def_id()
                            || *def == WellKnown::ClosedRange.def_id() =>
                    {
                        return args.first().cloned().unwrap_or_else(Ty::int);
                    }
                    (Ty::Opaque { def, args }, "Item") if *def == WellKnown::Stream.def_id() => {
                        return args.first().cloned().unwrap_or(Ty::Void);
                    }
                    (Ty::Dict(k, v), "Item") => {
                        return Ty::Tuple(vec![
                            finch_sema::TupleFieldTy {
                                label: None,
                                ty: (**k).clone(),
                            },
                            finch_sema::TupleFieldTy {
                                label: None,
                                ty: (**v).clone(),
                            },
                        ]);
                    }
                    (Ty::Set(elem), "Item") => return (**elem).clone(),
                    (Ty::Opaque { def, .. }, "Record") if *def == WellKnown::Decoder.def_id() => {
                        return Ty::well_known_opaque(WellKnown::RecordDecoder, vec![]);
                    }
                    _ => {}
                }
                Ty::AssocProj {
                    base: Box::new(norm_base),
                    trait_def: *trait_def,
                    assoc_name: assoc_name.clone(),
                }
            }
            Ty::Array(inner) => Ty::Array(Box::new(self.normalize_ty(inner, depth + 1))),
            Ty::Set(inner) => Ty::Set(Box::new(self.normalize_ty(inner, depth + 1))),
            Ty::Optional(inner) => Ty::Optional(Box::new(self.normalize_ty(inner, depth + 1))),
            Ty::Dict(k, v) => Ty::Dict(
                Box::new(self.normalize_ty(k, depth + 1)),
                Box::new(self.normalize_ty(v, depth + 1)),
            ),
            Ty::Result { ok, err } => Ty::Result {
                ok: Box::new(self.normalize_ty(ok, depth + 1)),
                err: Box::new(self.normalize_ty(err, depth + 1)),
            },
            Ty::Tuple(fields) => Ty::Tuple(
                fields
                    .iter()
                    .map(|f| finch_sema::TupleFieldTy {
                        label: f.label.clone(),
                        ty: self.normalize_ty(&f.ty, depth + 1),
                    })
                    .collect(),
            ),
            Ty::Struct { def, args } => Ty::Struct {
                def: *def,
                args: args
                    .iter()
                    .map(|a| self.normalize_ty(a, depth + 1))
                    .collect(),
            },
            Ty::Class { def, args } => Ty::Class {
                def: *def,
                args: args
                    .iter()
                    .map(|a| self.normalize_ty(a, depth + 1))
                    .collect(),
            },
            Ty::Enum { def, args } => Ty::Enum {
                def: *def,
                args: args
                    .iter()
                    .map(|a| self.normalize_ty(a, depth + 1))
                    .collect(),
            },
            Ty::Opaque { def, args } => Ty::Opaque {
                def: *def,
                args: args
                    .iter()
                    .map(|a| self.normalize_ty(a, depth + 1))
                    .collect(),
            },
            Ty::Fn {
                params,
                ret,
                param_sending,
                ret_sending,
            } => Ty::Fn {
                params: params
                    .iter()
                    .map(|p| self.normalize_ty(p, depth + 1))
                    .collect(),
                ret: Box::new(self.normalize_ty(ret, depth + 1)),
                param_sending: param_sending.clone(),
                ret_sending: *ret_sending,
            },
            _ => ty.clone(),
        }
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
                let mk = self.lower_ty(k);
                let mv = self.lower_ty(v);
                MirType::dict(mk, mv)
            }
            Ty::Set(elem) => MirType::set(self.lower_ty(elem)),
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
            Ty::Enum { def, args } => {
                if *def == WellKnown::Optional.def_id() {
                    let inner = args.first().cloned().unwrap_or(Ty::Void);
                    let eid = self.ensure_optional_enum(&inner);
                    return MirType::Enum(eid);
                }
                if *def == WellKnown::Result.def_id() {
                    let ok = args.first().cloned().unwrap_or(Ty::Void);
                    let err = args.get(1).cloned().unwrap_or(Ty::Never);
                    let eid = self.ensure_result_enum(&ok, &err);
                    return MirType::Enum(eid);
                }
                let eid = self.ensure_enum(*def, args);
                MirType::Enum(eid)
            }
            Ty::Opaque { def, args } => self.lower_opaque_ty(*def, args),
            Ty::Fn { params, ret, .. } => {
                let mparams = params.iter().map(|p| self.lower_ty(p)).collect();
                let mret = self.lower_ty(ret);
                MirType::Closure {
                    params: mparams,
                    ret: Box::new(mret),
                }
            }
            Ty::Existential { traits, is_send } => MirType::Existential {
                traits: traits.iter().map(|d| TraitId::new(d.raw())).collect(),
                is_send: *is_send,
            },
            Ty::AssocProj {
                base, assoc_name, ..
            } if assoc_name == "Iter" => {
                if let Ty::Array(elem) = base.as_ref() {
                    let elem_mty = self.lower_ty(elem);
                    let cid = self.ensure_array_cursor_class(elem_mty);
                    return MirType::Class(cid);
                }
                MirType::Void
            }
            // Unresolved/poison types fallback safely so lowering can finish reporting diagnostics.
            Ty::Param { .. } | Ty::AssocProj { .. } | Ty::SelfTy | Ty::Infer(_) | Ty::Error => {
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
                WellKnown::Utf8View | WellKnown::ScalarView => {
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

    /// Ensures a 1-field task-local heap box `ClassKind::ClosureEnv` for a shared mutable `var`.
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
            true,
            false,
            false,
            false,
            ClassKind::User,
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

    /// Ensures the 1-field ARC box `ListenerBox { raw: RawPtr }` wrapping a raw `Box<Listener>`
    /// pointer for `rt_listener_connections_stream` (which expects an ARC `*mut ObjHeader`).
    pub fn ensure_listener_box_class(&mut self) -> ClassId {
        if let Some(cid) = self.listener_box_class {
            return cid;
        }
        let cid = self.module.add_class(
            "ListenerBox",
            vec![FieldDef::immutable("raw", MirType::RawPtr)],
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

    /// Ensures the monomorphized `Optional<T>` enum (`0: none()`, `1: some(T)`).
    pub fn ensure_optional_enum(&mut self, inner: &Ty) -> EnumId {
        let key = (WellKnown::Optional.def_id(), vec![inner.clone()]);
        if let Some(&eid) = self.enum_cache.get(&key) {
            return eid;
        }
        let name = format!("Optional<{}>", self.package.display_ty(inner));
        let eid = self
            .module
            .add_enum(name, Vec::new(), true, false, false, Span::DUMMY);
        self.enum_cache.insert(key, eid);

        let minner = self.lower_ty(inner);
        let is_send = minner.is_send(&self.module);
        let reaches_cycle = minner.reaches_cycle(&self.module);
        let edef = &mut self.module.enums[eid.index()];
        edef.variants = vec![
            EnumVariantDef::new(OPT_NONE_TAG, "none", Vec::new()),
            EnumVariantDef::new(OPT_SOME_TAG, "some", vec![minner]),
        ];
        edef.is_send = is_send;
        edef.reaches_cycle = reaches_cycle;
        eid
    }

    /// Ensures the monomorphized `Result<T, E>` enum (`0: ok(T)`, `1: err(E)`).
    pub fn ensure_result_enum(&mut self, ok: &Ty, err: &Ty) -> EnumId {
        let key = (WellKnown::Result.def_id(), vec![ok.clone(), err.clone()]);
        if let Some(&eid) = self.enum_cache.get(&key) {
            return eid;
        }
        let name = format!(
            "Result<{}, {}>",
            self.package.display_ty(ok),
            self.package.display_ty(err)
        );
        let eid = self
            .module
            .add_enum(name, Vec::new(), true, false, false, Span::DUMMY);
        self.enum_cache.insert(key, eid);

        let mok = self.lower_ty(ok);
        let merr = self.lower_ty(err);
        let is_send = mok.is_send(&self.module) && merr.is_send(&self.module);
        let reaches_cycle = mok.reaches_cycle(&self.module) || merr.reaches_cycle(&self.module);
        let edef = &mut self.module.enums[eid.index()];
        edef.variants = vec![
            EnumVariantDef::new(RES_OK_TAG, "ok", vec![mok]),
            EnumVariantDef::new(RES_ERR_TAG, "err", vec![merr]),
        ];
        edef.is_send = is_send;
        edef.reaches_cycle = reaches_cycle;
        eid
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
        let display_name = self.package.display_ty(&Ty::Struct {
            def,
            args: args.to_vec(),
        });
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
            let mut subst = HashMap::new();
            for (gp, arg) in hs.generics.iter().zip(args.iter()) {
                subst.insert(gp.id, arg.clone());
            }
            let self_ty = Ty::Struct {
                def,
                args: args.to_vec(),
            };
            let mut fields = Vec::with_capacity(hs.fields.len());
            for f in &hs.fields {
                let resolved_fty = self.resolve_ty(&f.ty, &subst, Some(&self_ty));
                let mty = self.lower_ty(&resolved_fty);
                let fd = if f.is_var {
                    FieldDef::mutable(f.name.clone(), mty)
                } else {
                    FieldDef::immutable(f.name.clone(), mty)
                }
                .with_span(f.span);
                fields.push(fd);
            }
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

    /// Ensures a monomorphized user or well-known `enum` definition.
    pub fn ensure_enum(&mut self, def: DefId, args: &[Ty]) -> EnumId {
        let key = (def, args.to_vec());
        if let Some(&eid) = self.enum_cache.get(&key) {
            return eid;
        }
        let facts = self
            .package
            .type_facts
            .get(&def)
            .cloned()
            .unwrap_or_default();
        let display_name = self.package.display_ty(&Ty::Enum {
            def,
            args: args.to_vec(),
        });
        let span = self.enums.get(&def).map_or(Span::DUMMY, |e| e.span);

        let eid = self.module.add_enum(
            display_name,
            Vec::new(),
            facts.is_send,
            facts.can_cycle,
            facts.reaches_cycle,
            span,
        );
        self.enum_cache.insert(key, eid);

        if let Some(he) = self.enums.get(&def).copied() {
            let mut subst = HashMap::new();
            for (gp, arg) in he.generics.iter().zip(args.iter()) {
                subst.insert(gp.id, arg.clone());
            }
            let self_ty = Ty::Enum {
                def,
                args: args.to_vec(),
            };
            let mut variants = Vec::with_capacity(he.cases.len());
            for c in &he.cases {
                let mut payload_tys = Vec::with_capacity(c.payload.len());
                for pty in &c.payload {
                    let resolved = self.resolve_ty(pty, &subst, Some(&self_ty));
                    payload_tys.push(self.lower_ty(&resolved));
                }
                variants.push(EnumVariantDef {
                    tag: c.tag,
                    name: c.name.clone(),
                    fields: payload_tys,
                    span: c.span,
                });
            }
            let all_payload_send = variants
                .iter()
                .all(|v| v.fields.iter().all(|t| t.is_send(&self.module)));
            let any_reaches_cycle = facts.reaches_cycle
                || variants
                    .iter()
                    .any(|v| v.fields.iter().any(|t| t.reaches_cycle(&self.module)));
            let edef = &mut self.module.enums[eid.index()];
            edef.variants = variants;
            edef.is_send = facts.is_send && all_payload_send;
            edef.reaches_cycle = any_reaches_cycle;
            return eid;
        }

        // Well-known enum fallback when not present in `package.modules`.
        let variants = self.well_known_enum_variants(def, args);
        let all_payload_send = variants
            .iter()
            .all(|v| v.fields.iter().all(|t| t.is_send(&self.module)));
        let any_reaches_cycle = variants
            .iter()
            .any(|v| v.fields.iter().any(|t| t.reaches_cycle(&self.module)));
        let edef = &mut self.module.enums[eid.index()];
        edef.variants = variants;
        edef.is_send = all_payload_send;
        edef.reaches_cycle = any_reaches_cycle;
        eid
    }

    fn well_known_enum_variants(&mut self, def: DefId, args: &[Ty]) -> Vec<EnumVariantDef> {
        let Some(wk) = WellKnown::from_def_id(def) else {
            return Vec::new();
        };
        match wk {
            WellKnown::Never => Vec::new(),
            WellKnown::Optional => {
                let inner = args
                    .first()
                    .map(|t| self.lower_ty(t))
                    .unwrap_or(MirType::Void);
                vec![
                    EnumVariantDef::new(0, "none", Vec::new()),
                    EnumVariantDef::new(1, "some", vec![inner]),
                ]
            }
            WellKnown::Result => {
                let ok = args
                    .first()
                    .map(|t| self.lower_ty(t))
                    .unwrap_or(MirType::Void);
                let err = args
                    .get(1)
                    .map(|t| self.lower_ty(t))
                    .unwrap_or(MirType::Void);
                vec![
                    EnumVariantDef::new(0, "ok", vec![ok]),
                    EnumVariantDef::new(1, "err", vec![err]),
                ]
            }
            WellKnown::Field => {
                let inner = args
                    .first()
                    .map(|t| self.lower_ty(t))
                    .unwrap_or(MirType::Void);
                vec![
                    EnumVariantDef::new(0, "missing", Vec::new()),
                    EnumVariantDef::new(1, "present", vec![inner]),
                ]
            }
            WellKnown::NormalizationForm => vec![
                EnumVariantDef::new(0, "nfc", Vec::new()),
                EnumVariantDef::new(1, "nfd", Vec::new()),
                EnumVariantDef::new(2, "nfkc", Vec::new()),
                EnumVariantDef::new(3, "nfkd", Vec::new()),
            ],
            WellKnown::Ordering => vec![
                EnumVariantDef::new(0, "less", Vec::new()),
                EnumVariantDef::new(1, "equal", Vec::new()),
                EnumVariantDef::new(2, "greater", Vec::new()),
            ],
            WellKnown::EncodeError => vec![
                EnumVariantDef::new(0, "failed", vec![MirType::String]),
                EnumVariantDef::new(1, "ambiguousNull", Vec::new()),
                EnumVariantDef::new(2, "unsupportedName", vec![MirType::String]),
            ],
            WellKnown::DecodeError => vec![
                EnumVariantDef::new(0, "missingKey", vec![MirType::String]),
                EnumVariantDef::new(1, "unknownKey", vec![MirType::String]),
                EnumVariantDef::new(2, "duplicateKey", vec![MirType::String]),
                EnumVariantDef::new(3, "invalidValue", vec![MirType::String]),
            ],
            WellKnown::JsonError => vec![
                EnumVariantDef::new(0, "invalidSyntax", vec![MirType::String]),
                EnumVariantDef::new(1, "missingKey", vec![MirType::String]),
                EnumVariantDef::new(2, "unknownKey", vec![MirType::String]),
                EnumVariantDef::new(3, "duplicateKey", vec![MirType::String]),
                EnumVariantDef::new(4, "invalidValue", vec![MirType::String]),
                EnumVariantDef::new(5, "ambiguousNull", Vec::new()),
            ],
            WellKnown::IOError => vec![
                EnumVariantDef::new(0, "closed", Vec::new()),
                EnumVariantDef::new(1, "unsupported", Vec::new()),
                EnumVariantDef::new(2, "notFound", Vec::new()),
                EnumVariantDef::new(3, "other", vec![MirType::String]),
            ],
            WellKnown::SendError => vec![
                EnumVariantDef::new(0, "closed", Vec::new()),
                EnumVariantDef::new(1, "full", Vec::new()),
            ],
            WellKnown::ServiceError => vec![
                EnumVariantDef::new(0, "unavailable", Vec::new()),
                EnumVariantDef::new(1, "closed", Vec::new()),
                EnumVariantDef::new(2, "outcomeUnknown", Vec::new()),
            ],
            WellKnown::StartupError => {
                let svc_err = self.ensure_enum(WellKnown::ServiceError.def_id(), &[]);
                let e = args
                    .first()
                    .map(|t| self.lower_ty(t))
                    .unwrap_or(MirType::Void);
                vec![
                    EnumVariantDef::new(0, "service", vec![MirType::Enum(svc_err)]),
                    EnumVariantDef::new(1, "initialization", vec![e]),
                ]
            }
            WellKnown::TimeoutError => {
                let e = args
                    .first()
                    .map(|t| self.lower_ty(t))
                    .unwrap_or(MirType::Void);
                vec![
                    EnumVariantDef::new(0, "expired", Vec::new()),
                    EnumVariantDef::new(1, "failed", vec![e]),
                ]
            }
            WellKnown::CancellationError => {
                let e = args
                    .first()
                    .map(|t| self.lower_ty(t))
                    .unwrap_or(MirType::Void);
                vec![
                    EnumVariantDef::new(0, "cancelled", Vec::new()),
                    EnumVariantDef::new(1, "failed", vec![e]),
                ]
            }
            WellKnown::PermitAttempt => vec![
                EnumVariantDef::new(0, "granted", Vec::new()),
                EnumVariantDef::new(1, "busy", Vec::new()),
            ],
            _ => Vec::new(),
        }
    }

    /// Looks up a variant tag on `enum_id` by trying candidate case names in order,
    /// falling back to `default_tag` if none matches.
    pub fn find_enum_tag(&self, enum_id: EnumId, candidates: &[&str], default_tag: u32) -> u32 {
        if let Some(edef) = self.module.enum_def(enum_id) {
            for name in candidates {
                if let Some(v) = edef.variants.iter().find(|v| v.name == *name) {
                    return v.tag;
                }
            }
            if let Some(v) = edef.variant_by_tag(default_tag) {
                return v.tag;
            }
        }
        default_tag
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
        let display_name = self.package.display_ty(&Ty::Class {
            def,
            args: args.to_vec(),
        });
        let span = self.classes.get(&def).map_or(Span::DUMMY, |c| c.span);

        // Phase 1: insert placeholder to break recursive class cycles.
        let cid = self.module.add_class(
            display_name,
            Vec::new(),
            facts.has_drop,
            facts.can_cycle,
            facts.reaches_cycle,
            facts.is_send,
            ClassKind::User,
            span,
        );
        self.class_cache.insert(key, cid);

        // Phase 2: populate concrete fields & weak flags.
        let self_ty = Ty::Class {
            def,
            args: args.to_vec(),
        };
        if let Some(hc) = self.classes.get(&def).copied() {
            let mut subst = HashMap::new();
            for (gp, arg) in hc.generics.iter().zip(args.iter()) {
                subst.insert(gp.id, arg.clone());
            }
            let mut fields = Vec::with_capacity(hc.fields.len());
            for f in &hc.fields {
                let resolved_fty = self.resolve_ty(&f.ty, &subst, Some(&self_ty));
                let mty = self.lower_ty(&resolved_fty);
                let fd = if f.is_weak {
                    FieldDef::weak(f.name.clone(), mty)
                } else if f.is_var {
                    FieldDef::mutable(f.name.clone(), mty)
                } else {
                    FieldDef::immutable(f.name.clone(), mty)
                }
                .with_span(f.span);
                fields.push(fd);
            }
            let cdef = &mut self.module.classes[cid.index()];
            cdef.fields = fields;
        }

        // Phase 3: enqueue `Drop.drop` method if this class implements `Drop`.
        if let Some((_, drop_mdef)) = self.find_drop_method(def) {
            let drop_fid = self.request_function(drop_mdef, Some(self_ty), Vec::new());
            let cdef = &mut self.module.classes[cid.index()];
            cdef.has_drop = true;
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
            Some(WellKnown::Atomic) => (false, true, false),
            Some(WellKnown::Mutex) => (false, true, false),
            Some(WellKnown::Semaphore) => (false, true, false),
            Some(WellKnown::Service) => (false, true, false),
            Some(WellKnown::Channel) => (false, true, false),
            Some(WellKnown::Cancellation) => (true, true, false),
            Some(WellKnown::Pool) => (true, true, false),
            Some(WellKnown::Feeder) => {
                let elem_send = args.first().is_none_or(|t| self.is_ty_send(t));
                (true, elem_send, false)
            }
            Some(WellKnown::Socket) => (false, true, true),
            Some(WellKnown::File | WellKnown::Reader) => (false, false, true),
            Some(WellKnown::Hasher) => (false, false, false),
            _ => (false, facts.is_send, facts.has_drop),
        };

        let oid = self.module.add_opaque(
            display_name,
            needs_arc,
            is_send,
            facts.can_cycle,
            facts.reaches_cycle,
            has_drop,
        );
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
            Ty::Existential { is_send, .. } => *is_send,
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

    /// Produces a constant operand for a `finch_sema::ConstValue`.
    pub fn lower_const_value(
        &mut self,
        cv: &finch_sema::ConstValue,
        expected_ty: &MirType,
    ) -> Operand {
        match cv {
            finch_sema::ConstValue::Void => Operand::const_void(),
            finch_sema::ConstValue::Bool(b) => Operand::const_bool(*b),
            finch_sema::ConstValue::Int { kind, value } => Operand::Const(MirConst::Int {
                value: *value,
                bits: kind.bits(),
                signed: kind.is_signed(),
            }),
            finch_sema::ConstValue::FloatBits(bits) => Operand::Const(MirConst::Float64(*bits)),
            finch_sema::ConstValue::String(s) => Operand::const_str(s.clone()),
            _ => self.default_const_operand(expected_ty),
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
                Operand::Const(MirConst::EmptyBuffer(ty.clone()))
            }
            MirType::RawPtr
            | MirType::OpaqueHandle(_)
            | MirType::Stream(_)
            | MirType::FnPtr { .. } => Operand::Const(MirConst::NullPtr),
            _ => Operand::Const(MirConst::NullPtr),
        }
    }
}
