//! One cursor protocol for `for`, `iter()`, `cursor(in:)` and `withCursor`.
//! Opening a stream owns a producer scope. Iterating an existing position
//! only borrows that position, even if it was opened by a stream.

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::{
    DefId, HirBlock, HirConformance, HirExpr, HirPattern, Ty, WellKnown,
    traits::builtin_iterable_item,
};

use super::LowerCtx;
use super::fn_lower::{CleanupFrame, FnLowerer, LoopFrame};
use super::types::{OPT_NONE_TAG, OPT_SOME_TAG};
use crate::ir::{
    AggregateKind, BinaryOp, ClassKind, FieldDef, LocalId, MirCallee, MirConst, MirType, Operand,
    Place, Rvalue,
};

pub(super) fn iter_of(ty: &Ty) -> Ty {
    Ty::AssocProj {
        base: Box::new(ty.clone()),
        trait_def: WellKnown::Iterable.def_id(),
        assoc_name: "Iter".into(),
    }
}

pub(super) fn cursor_source(ty: &Ty) -> Option<&Ty> {
    match ty {
        Ty::AssocProj {
            base,
            trait_def,
            assoc_name,
        } if assoc_name == "Iter"
            && (*trait_def == WellKnown::Iterable.def_id()
                || *trait_def == WellKnown::Sequence.def_id())
            && builtin_iterable_item(base).is_some() =>
        {
            Some(base)
        }
        _ => None,
    }
}

fn is_stream(ty: &Ty) -> bool {
    matches!(ty, Ty::Opaque { def, .. } if *def == WellKnown::Stream.def_id())
}

fn is_utf8_view(ty: &Ty) -> bool {
    matches!(ty, Ty::Opaque { def, .. } if *def == WellKnown::Utf8View.def_id())
}

fn is_range(ty: &Ty) -> Option<bool> {
    if let Ty::Opaque { def, .. } = ty {
        if *def == WellKnown::Range.def_id() {
            return Some(false);
        }
        if *def == WellKnown::ClosedRange.def_id() {
            return Some(true);
        }
    }
    None
}

impl LowerCtx<'_> {
    pub(super) fn is_cursor(&self, ty: &Ty) -> bool {
        cursor_source(ty).is_some()
            || self
                .find_conformance(ty, WellKnown::Cursor.def_id())
                .is_some()
    }

    pub(super) fn builtin_cursor_layout(&mut self, source: &Ty) -> MirType {
        if let Some(inclusive) = is_range(source) {
            return MirType::Class(self.ensure_range_cursor_class(inclusive));
        }
        if is_stream(source) {
            return MirType::OpaqueHandle(self.ensure_stream_cursor_opaque());
        }
        if let Some(cid) = self.snapshot_cursor_class.get(source) {
            return MirType::Class(*cid);
        }
        let (name, kind, first, values) = match source {
            Ty::Dict(k, v) => (
                "DictionaryCursor",
                ClassKind::User,
                MirType::array(self.lower_ty(k)),
                Some(MirType::array(self.lower_ty(v))),
            ),
            Ty::String => (
                "StringCursor",
                ClassKind::StringCursor,
                MirType::String,
                None,
            ),
            view if is_utf8_view(view) => {
                ("Utf8Cursor", ClassKind::StringCursor, MirType::String, None)
            }
            _ => {
                let Some(item) = builtin_iterable_item(source) else {
                    return MirType::Void;
                };
                let elem = self.lower_ty(&item);
                return MirType::Class(self.ensure_array_cursor_class(elem));
            }
        };
        let mut fields = vec![
            FieldDef::immutable("snapshot", first),
            FieldDef::mutable("index", MirType::i64()),
            FieldDef::immutable("len", MirType::i64()),
        ];
        if let Some(values) = values {
            fields.push(FieldDef::immutable("values", values));
        }
        let cid =
            self.module
                .add_class(name, fields, false, false, false, false, kind, Span::DUMMY);
        self.snapshot_cursor_class.insert(source.clone(), cid);
        MirType::Class(cid)
    }
}

impl FnLowerer<'_, '_> {
    fn cursor_temp(&mut self, ty: &Ty, value: Operand, span: Span) -> LocalId {
        let mty = self.ctx.lower_ty(ty);
        let local = self.b.new_temp(mty, None, span);
        self.b.assign(local, Rvalue::Use(value), span);
        local
    }

    fn cursor_call(
        &mut self,
        symbol: &str,
        args: Vec<Operand>,
        ty: MirType,
        span: Span,
    ) -> LocalId {
        let out = self.b.new_temp(ty, None, span);
        self.emit_runtime_call(symbol, args, Some(Place::local(out)), span);
        out
    }

    /// Open a fresh position, or take another claim on an existing one.
    pub(super) fn open_position(
        &mut self,
        source: Operand,
        ty: &Ty,
        scope: Option<Operand>,
        span: Span,
    ) -> LocalId {
        if self.ctx.is_cursor(ty) {
            return self.cursor_temp(ty, source, span);
        }
        let cursor_ty = self.resolve_ty(&iter_of(ty));
        let mty = self.ctx.lower_ty(&cursor_ty);
        let cur = self.b.new_temp(mty.clone(), Some("cursor".into()), span);
        if is_stream(ty) {
            let Some(scope) = scope else {
                self.emit_internal_error("opening a stream requires a traversal scope", span);
                return cur;
            };
            self.emit_runtime_call(
                symbols::RT_STREAM_OPEN_CURSOR,
                vec![source, scope],
                Some(Place::local(cur)),
                span,
            );
        } else if builtin_iterable_item(ty).is_some() {
            let MirType::Class(class_id) = mty else {
                self.emit_internal_error(format!("no cursor layout for {ty:?}"), span);
                return cur;
            };
            let fields = self.snapshot_fields(ty, source, span);
            self.b
                .assign(cur, Rvalue::AllocClass { class_id, fields }, span);
        } else {
            let (conf, requirement, args) = if let Some(sequence) = self
                .ctx
                .implicit_conformance(ty, WellKnown::Sequence.def_id())
            {
                (Some(sequence), WellKnown::SequenceIterMethod, vec![source])
            } else if let Some(scope) = scope {
                let iterable = self
                    .ctx
                    .implicit_conformance(ty, WellKnown::Iterable.def_id());
                (
                    iterable,
                    WellKnown::IterableCursorMethod,
                    vec![source, scope],
                )
            } else {
                self.emit_internal_error(format!("no Sequence implementation for {ty:?}"), span);
                return cur;
            };
            self.call_iteration_method(ty, conf, requirement, args, cur, span);
        }
        cur
    }

    fn call_iteration_method(
        &mut self,
        ty: &Ty,
        conf: Option<&HirConformance>,
        requirement: WellKnown,
        args: Vec<Operand>,
        dest: LocalId,
        span: Span,
    ) {
        let method = conf.and_then(|c| self.ctx.implementation(c, requirement.def_id()));
        if let Some(def) = method {
            let fid = self.ctx.request_function(def, Some(ty.clone()), Vec::new());
            self.emit_direct_call(fid, args, Some(Place::local(dest)), span);
        } else {
            let name = self.ctx.package.def_name(requirement.def_id());
            self.emit_internal_error(format!("missing `{name}` implementation for {ty:?}"), span);
        }
    }

    fn snapshot_fields(&mut self, ty: &Ty, source: Operand, span: Span) -> Vec<Operand> {
        let src = self.cursor_temp(ty, source, span);
        if let Some(inclusive) = is_range(ty) {
            let lo = Operand::Copy(Place::local(src).field(0));
            let hi = Operand::Copy(Place::local(src).field(1));
            let available = self.b.new_temp(MirType::Bool, None, span);
            self.b.assign(
                available,
                Rvalue::BinaryOp {
                    op: if inclusive {
                        BinaryOp::Le
                    } else {
                        BinaryOp::Lt
                    },
                    lhs: lo.clone(),
                    rhs: hi.clone(),
                },
                span,
            );
            return vec![lo, hi, Operand::move_local(available)];
        }
        let mut values = None;
        let snapshot = match ty {
            // The two runtime operations visit occupied slots in exactly
            // the same order on this one immutable dictionary snapshot.
            Ty::Dict(k, v) => {
                let keys_ty = MirType::array(self.ctx.lower_ty(k));
                let values_ty = MirType::array(self.ctx.lower_ty(v));
                let keys = self.cursor_call(
                    "rt_dict_keys_array",
                    vec![Operand::copy_local(src)],
                    keys_ty,
                    span,
                );
                values = Some(self.cursor_call(
                    "rt_dict_values_array",
                    vec![Operand::copy_local(src)],
                    values_ty,
                    span,
                ));
                keys
            }
            Ty::Set(t) => {
                let arr = MirType::array(self.ctx.lower_ty(t));
                self.cursor_call("rt_set_to_array", vec![Operand::copy_local(src)], arr, span)
            }
            Ty::Opaque { def, .. } if *def == WellKnown::Utf16View.def_id() => {
                let ty = MirType::array(MirType::u16());
                let units = self.unicode_call(
                    finch_abi::builtins::BuiltinId::rt_text_utf16_units,
                    Operand::Copy(Place::local(src).field(0)),
                    ty.clone(),
                    span,
                );
                let array = self.b.new_temp(ty, None, span);
                self.b.assign(array, Rvalue::Use(units), span);
                array
            }
            // A UTF-8 view already owns the immutable string that contains its
            // bytes. Preserve that snapshot even when the original is reassigned.
            view if is_utf8_view(view) => {
                self.read_projected_place(Place::local(src).field(0), MirType::String, None, span)
            }
            Ty::Opaque { .. } => self.cursor_call(
                "rt_string_scalars_to_array",
                vec![Operand::Copy(Place::local(src).field(0))],
                MirType::array(MirType::u32()),
                span,
            ),
            _ => src,
        };
        let len_fn = if *ty == Ty::String || is_utf8_view(ty) {
            symbols::RT_STRING_BYTE_LEN
        } else {
            symbols::RT_ARRAY_LEN
        };
        let len = self.cursor_call(
            len_fn,
            vec![Operand::copy_local(snapshot)],
            MirType::i64(),
            span,
        );
        let mut fields = vec![
            Operand::move_local(snapshot),
            Operand::const_i64(0),
            Operand::move_local(len),
        ];
        if let Some(values) = values {
            fields.push(Operand::move_local(values));
        }
        fields
    }

    /// Pull exactly once. The outer optional is the end marker even when
    /// the payload is itself an optional.
    fn pull_position(&mut self, cur: LocalId, cursor_ty: &Ty, item: &Ty, span: Span) -> LocalId {
        let eid = self.ctx.ensure_optional_enum(item);
        let out = self
            .b
            .new_temp(MirType::Enum(eid), Some("cursor_next".into()), span);
        let Some(source) = cursor_source(cursor_ty) else {
            self.call_iteration_method(
                cursor_ty,
                self.ctx
                    .implicit_conformance(cursor_ty, WellKnown::Cursor.def_id()),
                WellKnown::CursorNextMethod,
                vec![Operand::copy_local(cur)],
                out,
                span,
            );
            return out;
        };
        if is_stream(source) {
            let ready = self.b.new_block();
            let cancel = self
                .b
                .func()
                .is_cancellable
                .then(|| self.make_cancel_block(span));
            self.b.call(
                MirCallee::runtime(symbols::RT_STREAM_CURSOR_NEXT),
                vec![Operand::copy_local(cur)],
                Some(Place::local(out)),
                ready,
                None,
                cancel,
                false,
                span,
            );
            self.b.switch_to_block(ready);
            return out;
        }
        let field = |n| Place::local(cur).class_field(n);
        let some = self.b.new_block();
        let none = self.b.new_block();
        let join = self.b.new_block();
        let range = is_range(source);
        let available = if range.is_some() {
            Operand::Copy(field(2))
        } else {
            let check = self.b.new_temp(MirType::Bool, None, span);
            self.b.assign(
                check,
                Rvalue::BinaryOp {
                    op: BinaryOp::Lt,
                    lhs: Operand::Copy(field(1)),
                    rhs: Operand::Copy(field(2)),
                },
                span,
            );
            Operand::move_local(check)
        };
        self.b.switch_int(available, vec![(1, some)], none, span);
        self.b.switch_to_block(some);
        let item_mty = self.ctx.lower_ty(item);
        let value = self.b.new_temp(item_mty, Some("next_value".into()), span);
        if let Some(inclusive) = range {
            self.b
                .assign(value, Rvalue::Use(Operand::Copy(field(0))), span);
            let next = self.b.new_temp(MirType::i64(), None, span);
            self.b.assign(
                next,
                Rvalue::BinaryOp {
                    op: BinaryOp::WrapAdd,
                    lhs: Operand::copy_local(value),
                    rhs: Operand::const_i64(1),
                },
                span,
            );
            // A closed range may end at Int.max. Use the value just yielded
            // to decide if another element exists before using its successor.
            self.b.assign(
                field(2),
                Rvalue::BinaryOp {
                    op: BinaryOp::Lt,
                    lhs: Operand::copy_local(if inclusive { value } else { next }),
                    rhs: Operand::Copy(field(1)),
                },
                span,
            );
            self.b
                .assign(field(0), Rvalue::Use(Operand::move_local(next)), span);
        } else {
            let index = self.b.new_temp(MirType::i64(), None, span);
            self.b
                .assign(index, Rvalue::Use(Operand::Copy(field(1))), span);
            let step = match source {
                Ty::Dict(..) => {
                    self.b.assign(
                        value,
                        Rvalue::Aggregate {
                            kind: AggregateKind::Tuple,
                            operands: vec![
                                Operand::Copy(field(0).index(index)),
                                Operand::Copy(field(3).index(index)),
                            ],
                        },
                        span,
                    );
                    Operand::const_i64(1)
                }
                Ty::String => {
                    self.emit_runtime_call(
                        symbols::RT_STRING_CLUSTER_AT,
                        vec![Operand::Copy(field(0)), Operand::copy_local(index)],
                        Some(Place::local(value)),
                        span,
                    );
                    let len = self.cursor_call(
                        symbols::RT_STRING_BYTE_LEN,
                        vec![Operand::copy_local(value)],
                        MirType::i64(),
                        span,
                    );
                    Operand::move_local(len)
                }
                view if is_utf8_view(view) => {
                    self.emit_runtime_call(
                        symbols::RT_STRING_BYTE_AT,
                        vec![Operand::Copy(field(0)), Operand::copy_local(index)],
                        Some(Place::local(value)),
                        span,
                    );
                    Operand::const_i64(1)
                }
                _ => {
                    self.b.assign(
                        value,
                        Rvalue::Use(Operand::Copy(field(0).index(index))),
                        span,
                    );
                    Operand::const_i64(1)
                }
            };
            self.b.assign(
                field(1),
                Rvalue::BinaryOp {
                    op: BinaryOp::Add,
                    lhs: Operand::move_local(index),
                    rhs: step,
                },
                span,
            );
        }
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: eid,
                    tag: OPT_SOME_TAG,
                },
                operands: vec![Operand::move_local(value)],
            },
            span,
        );
        self.b.goto(join, span);
        self.b.switch_to_block(none);
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: eid,
                    tag: OPT_NONE_TAG,
                },
                operands: vec![],
            },
            span,
        );
        self.b.goto(join, span);
        self.b.switch_to_block(join);
        out
    }

    /// Only fresh traversals can own work. A borrowed cursor never gains
    /// a close action, even if its implementation happens to be a stream.
    fn start_traversal(&mut self, source: Operand, ty: &Ty, span: Span) -> LocalId {
        if self.ctx.is_cursor(ty) {
            return self.cursor_temp(ty, source, span);
        }
        let scope = self.cursor_call(
            symbols::RT_SCOPE_BEGIN,
            vec![Operand::Const(MirConst::NullPtr)],
            MirType::RawPtr,
            span,
        );
        self.cleanup_stack
            .push(CleanupFrame::ChildScope { scope_local: scope });
        let cur = self.open_position(source, ty, Some(Operand::copy_local(scope)), span);
        if is_stream(ty) {
            self.cleanup_stack.pop();
            self.cleanup_stack.push(CleanupFrame::StreamCursor {
                cursor_local: cur,
                scope_local: scope,
            });
        }
        cur
    }

    fn end_traversal(&mut self, depth: usize, cur: LocalId, span: Span) {
        self.drain_child_scopes_to(depth, span);
        self.cleanup_stack.truncate(depth);
        // The drain may still use the cursor. Its snapshot is no longer
        // needed once any producer has stopped.
        self.b.storage_dead(cur, span);
    }

    pub(super) fn lower_for_stmt(
        &mut self,
        pattern: &HirPattern,
        iterable: &HirExpr,
        item_ty: &Ty,
        body: &HirBlock,
        span: Span,
    ) {
        let ty = self.resolve_ty(&iterable.ty);
        let source = self.lower_expr(iterable);
        if !self.is_live() {
            return;
        }
        let depth = self.cleanup_stack.len();
        let cur = self.start_traversal(source, &ty, span);
        let cursor_ty = self.resolve_ty(&iter_of(&ty));
        let item = self.resolve_ty(item_ty);
        let header = self.b.new_block();
        let some = self.b.new_block();
        let advance = self.b.new_block();
        let done = self.b.new_block();
        self.b.goto(header, span);
        self.b.switch_to_block(header);
        let opt = self.pull_position(cur, &cursor_ty, &item, span);
        let discr = self.b.new_temp(MirType::i64(), None, span);
        self.b
            .assign(discr, Rvalue::Discriminant(Place::local(opt)), span);
        self.b.switch_int(
            Operand::move_local(discr),
            vec![(i128::from(OPT_SOME_TAG), some)],
            done,
            span,
        );
        self.b.switch_to_block(some);
        let item_mty = self.ctx.lower_ty(&item);
        let payload = if item_mty.is_void() {
            Operand::const_void()
        } else {
            // The optional still owns its payload until it is dropped.
            Operand::Copy(Place::local(opt).variant_payload(OPT_SOME_TAG, 0))
        };
        let value = self.b.new_temp(item_mty, Some("loop_item".into()), span);
        self.b.assign(value, Rvalue::Use(payload), span);
        self.b.storage_dead(opt, span);
        let binding_depth = self.binding_depth();
        self.loop_stack.push(LoopFrame {
            binding_depth,
            continue_block: advance,
            break_block: done,
            cleanup_depth: self.cleanup_stack.len(),
        });
        self.bind_irrefutable_pattern(pattern, Place::local(value));
        self.b.storage_dead(value, span);
        let _ = self.lower_block_contents(body);
        self.leave_bindings(binding_depth, span);
        if self.is_live() {
            self.b.goto(advance, body.span);
        }
        self.loop_stack.pop();
        self.b.switch_to_block(advance);
        self.b.poll_check(span);
        self.b.goto(header, span);
        self.b.switch_to_block(done);
        self.b.storage_dead(opt, span);
        self.end_traversal(depth, cur, span);
    }

    pub(super) fn lower_iteration_call(
        &mut self,
        protocol: WellKnown,
        method: DefId,
        ty: &Ty,
        args: &[Operand],
        ret: &Ty,
        span: Span,
    ) -> Option<Operand> {
        let receiver = args.first()?.clone();
        let result = match protocol {
            WellKnown::Sequence => self.open_position(receiver, ty, None, span),
            WellKnown::Iterable if method == WellKnown::IterableWithCursorMethod.def_id() => {
                let body = args.get(1)?.clone();
                return Some(self.with_position(receiver, ty, body, ret, span));
            }
            WellKnown::Iterable => self.open_position(receiver, ty, args.get(1).cloned(), span),
            WellKnown::Cursor => {
                let Ty::Optional(item) = self.resolve_ty(ret) else {
                    return None;
                };
                let cur = self.cursor_temp(ty, receiver, span);
                let next = self.pull_position(cur, ty, &item, span);
                if self.is_live() {
                    self.b.storage_dead(cur, span);
                }
                next
            }
            _ => return None,
        };
        Some(Operand::move_local(result))
    }

    fn with_position(
        &mut self,
        receiver: Operand,
        ty: &Ty,
        body: Operand,
        ret: &Ty,
        span: Span,
    ) -> Operand {
        let depth = self.cleanup_stack.len();
        let cur = self.start_traversal(receiver, ty, span);
        let cursor_mty = self.lower_ty(&iter_of(ty));
        let result = self.lower_ty(ret);
        let callback = self.b.new_temp(
            MirType::Closure {
                params: vec![cursor_mty],
                ret: Box::new(result.clone()),
            },
            None,
            span,
        );
        self.b.assign(callback, Rvalue::Use(body), span);
        let dest =
            (!result.is_void()).then(|| self.b.new_temp(result, Some("with_cursor".into()), span));
        let ready = self.b.new_block();
        let cancel = self
            .b
            .func()
            .is_cancellable
            .then(|| self.make_cancel_block(span));
        self.b.call(
            MirCallee::Closure(Place::local(callback)),
            vec![Operand::copy_local(cur)],
            dest.map(Place::local),
            ready,
            None,
            cancel,
            false,
            span,
        );
        self.b.switch_to_block(ready);
        self.end_traversal(depth, cur, span);
        self.b.storage_dead(callback, span);
        dest.map_or_else(Operand::const_void, Operand::move_local)
    }
}
