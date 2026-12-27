//! One cursor protocol for `for`, `iter()`, `cursor(in:)` and `withCursor`.
//! Opening a stream owns a producer scope. Iterating an existing position
//! only borrows that position, even if it was opened by a stream.

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::{
    DefId, HirBlock, HirConformance, HirExpr, HirPattern, IntKind, Ty, WellKnown,
    traits::builtin_iterable_item,
};

use super::LowerCtx;
use super::fn_lower::{CleanupFrame, FnLowerer, LoopFrame};
use super::types::{OPT_NONE_TAG, OPT_SOME_TAG, int_const, int_kind_to_mir};
use crate::ir::{
    AggregateKind, BinaryOp, BlockId, ClassKind, FieldDef, FuncId, LocalId, MirCallee, MirType,
    Operand, Place, Rvalue,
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

fn is_view(ty: &Ty, view: WellKnown) -> bool {
    matches!(ty, Ty::Opaque { def, .. } if *def == view.def_id())
}

/// How a built-in cursor finds its next value. A set and the views of a
/// string other than its bytes are walked as arrays.
#[derive(Clone, Copy)]
pub(super) enum CursorKind {
    Range { inclusive: bool, kind: IntKind },
    Stream,
    Dictionary,
    Clusters,
    Bytes,
    Array,
}

impl CursorKind {
    pub(super) fn of(source: &Ty) -> Self {
        match source {
            _ if is_stream(source) => Self::Stream,
            Ty::Dict(..) => Self::Dictionary,
            Ty::String => Self::Clusters,
            _ if is_view(source, WellKnown::Utf8View) => Self::Bytes,
            _ => match walked_range(source) {
                Some((inclusive, kind)) => Self::Range { inclusive, kind },
                None => Self::Array,
            },
        }
    }

    /// The runtime function that measures what the cursor walks, in the
    /// unit of its offsets.
    pub(super) fn length_symbol(self) -> &'static str {
        match self {
            Self::Clusters | Self::Bytes => symbols::RT_STRING_BYTE_LEN,
            _ => symbols::RT_ARRAY_LEN,
        }
    }
}

/// Whether a range that can be walked includes its upper bound, and its
/// integer type. The checker refuses to walk any other range.
pub(super) fn walked_range(ty: &Ty) -> Option<(bool, IntKind)> {
    let Some(Ty::Int(kind)) = ty.walked_range_element() else {
        return None;
    };
    let inclusive = ty.nominal_def() == Some(WellKnown::ClosedRange.def_id());
    Some((inclusive, *kind))
}

impl LowerCtx<'_> {
    pub(super) fn is_cursor(&self, ty: &Ty) -> bool {
        cursor_source(ty).is_some()
            || self
                .find_conformance(ty, WellKnown::Cursor.def_id())
                .is_some()
    }

    pub(super) fn builtin_cursor_layout(&mut self, source: &Ty) -> MirType {
        if let Some(cid) = self.snapshot_cursor_class.get(source) {
            return MirType::Class(*cid);
        }
        let (name, class, first, values) = match (CursorKind::of(source), source) {
            (CursorKind::Range { inclusive, kind }, _) => {
                let element = int_kind_to_mir(kind);
                return MirType::Class(self.ensure_range_cursor_class(inclusive, element));
            }
            (CursorKind::Stream, _) => {
                return MirType::OpaqueHandle(self.ensure_stream_cursor_opaque());
            }
            (CursorKind::Dictionary, Ty::Dict(k, v)) => (
                "DictionaryCursor",
                ClassKind::User,
                MirType::array(self.lower_ty(k)),
                Some(MirType::array(self.lower_ty(v))),
            ),
            (CursorKind::Clusters, _) => (
                "StringCursor",
                ClassKind::StringCursor,
                MirType::String,
                None,
            ),
            (CursorKind::Bytes, _) => {
                ("Utf8Cursor", ClassKind::StringCursor, MirType::String, None)
            }
            (CursorKind::Array | CursorKind::Dictionary, _) => {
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
        let cid = self.add_own_class(name, fields, false, false, class);
        self.snapshot_cursor_class.insert(source.clone(), cid);
        MirType::Class(cid)
    }
}

impl FnLowerer<'_, '_> {
    fn cursor_temp(&mut self, ty: &Ty, value: Operand, span: Span) -> LocalId {
        let mty = self.ctx.lower_ty(ty);

        self.b.save(value, mty, span)
    }

    fn cursor_call(
        &mut self,
        symbol: &str,
        args: Vec<Operand>,
        ty: MirType,
        span: Span,
    ) -> LocalId {
        self.b.runtime_value(symbol, args, ty, span)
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
            self.call_direct(fid, args, Some(dest), span);
        } else {
            let name = self.ctx.package.def_name(requirement.def_id());
            self.emit_internal_error(format!("missing `{name}` implementation for {ty:?}"), span);
        }
    }

    fn snapshot_fields(&mut self, ty: &Ty, source: Operand, span: Span) -> Vec<Operand> {
        let src = self.cursor_temp(ty, source, span);
        let kind = CursorKind::of(ty);
        if let CursorKind::Range { inclusive, .. } = kind {
            let lo = Operand::field(src, 0);
            let hi = Operand::field(src, 1);
            let available = self.b.test(
                if inclusive {
                    BinaryOp::Le
                } else {
                    BinaryOp::Lt
                },
                lo.clone(),
                hi.clone(),
                span,
            );
            return vec![lo, hi, Operand::move_local(available)];
        }
        let (items, values) = self.ctx.snapshot(&mut self.b, src.into(), ty, span);
        let snapshot = match ty {
            Ty::Dict(..) | Ty::Set(_) => items.local,
            _ if is_view(ty, WellKnown::Utf16View) => {
                let ty = MirType::array(MirType::u16());
                let units = self.unicode_call(
                    finch_abi::builtins::BuiltinId::rt_text_utf16_units,
                    Operand::field(src, 0),
                    ty.clone(),
                    span,
                );

                self.b.save(units, ty, span)
            }
            // A UTF-8 view already owns the immutable string that contains its
            // bytes. Preserve that snapshot even when the original is reassigned.
            _ if is_view(ty, WellKnown::Utf8View) => {
                self.read_projected_place(Place::local(src).field(0), MirType::String, None, span)
            }
            _ if is_view(ty, WellKnown::ScalarView) || is_view(ty, WellKnown::Utf32View) => self
                .cursor_call(
                    symbols::RT_STRING_SCALARS_TO_ARRAY,
                    vec![Operand::field(src, 0)],
                    MirType::array(MirType::u32()),
                    span,
                ),
            _ => src,
        };
        let len = self.cursor_call(
            kind.length_symbol(),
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
            fields.push(Operand::Move(values));
        }
        fields
    }

    /// A stream over a source that supplies a cursor. Each traversal opens its
    /// own cursor in the scope of the traversal. A source that is a cursor
    /// already keeps its position.
    pub(super) fn stream_positions(&mut self, source: Operand, ty: &Ty, span: Span) -> Operand {
        if is_stream(ty) {
            return source;
        }
        let cursor = self.resolve_ty(&iter_of(ty));
        let item = self.resolve_ty(&Ty::AssocProj {
            base: Box::new(cursor.clone()),
            trait_def: WellKnown::Cursor.def_id(),
            assoc_name: "Item".into(),
        });
        let scope = Ty::well_known_opaque(WellKnown::Scope, vec![]);
        let next = Ty::Optional(Box::new(item.clone()));
        let cached = self.ctx.stream_positions.get(ty).copied();
        let (open, step) = cached.unwrap_or_else(|| {
            let held = self.ctx.lower_ty(ty);
            let env = MirType::Class(
                self.ctx
                    .ensure_closure_env_class(std::slice::from_ref(&held)),
            );
            let open = self.synthesize("open", env, &scope, &cursor, span, |f, scope| {
                let source = Operand::Copy(Place::local(LocalId::new(1)).class_field(0));
                let source = f.b.save(source, held, span);
                let scope = Some(Operand::copy_local(scope));
                f.open_position(Operand::move_local(source), ty, scope, span)
            });
            let step = self.synthesize("step", MirType::RawPtr, &cursor, &next, span, |f, cur| {
                f.pull_position(cur, &cursor, &item, span)
            });
            self.ctx.stream_positions.insert(ty.clone(), (open, step));
            (open, step)
        });
        let mut closure = |func, input: &Ty, output: &Ty, captures| {
            let ty = Ty::func(vec![input.clone()], output.clone());
            let ty = self.ctx.lower_ty(&ty);
            let value = Rvalue::AllocClosure { func, captures };
            Operand::move_local(self.b.compute(ty, value, span))
        };
        let open = closure(open, &scope, &cursor, vec![source]);
        let step = closure(step, &cursor, &next, Vec::new());
        let stream = MirType::stream(self.ctx.lower_ty(&item));
        let stream =
            self.b
                .runtime_value(symbols::RT_STREAM_FROM_PULL, vec![open, step], stream, span);
        Operand::move_local(stream)
    }

    /// Write the body of a closure with one parameter.
    fn synthesize(
        &mut self,
        name: &str,
        env: MirType,
        input: &Ty,
        output: &Ty,
        span: Span,
        body: impl FnOnce(&mut FnLowerer<'_, '_>, LocalId) -> LocalId,
    ) -> FuncId {
        let params = vec![
            (Some("_env".into()), env, span),
            (Some("input".into()), self.ctx.lower_ty(input), span),
        ];
        let ret = self.ctx.lower_ty(output);
        let symbol = format!("$stream_{name}_{}", self.ctx.fresh_synthetic_id());
        let func = self.ctx.reserve_func(symbol, params, ret, span);
        let b = self.ctx.take_builder(func);
        let subst = self.subst.clone();
        let mut f = FnLowerer::new(self.ctx, b, subst, None, output.clone(), false);
        f.b.func_mut().is_cancellable = true;
        let result = body(&mut f, LocalId::new(2));
        if f.is_live() {
            f.emit_return(Some(Operand::move_local(result)), span);
        }
        let finished = f.finish();
        self.ctx.module.functions[func.index()] = finished;
        func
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
            let next = MirCallee::runtime(symbols::RT_STREAM_CURSOR_NEXT);
            let cursor = vec![Operand::copy_local(cur)];
            self.call_into(next, cursor, Some(out), Self::cancel_edge, span);
            return out;
        }
        let (value, none) = self.read_position(cur, source, item, span);
        let blocks = (self.b.current_block(), none);
        let some = Rvalue::variant(eid, OPT_SOME_TAG, vec![Operand::move_local(value)]);
        let none = Rvalue::variant(eid, OPT_NONE_TAG, vec![]);
        self.b.choose(out, blocks, (some, none), span);
        out
    }

    /// Read the next value of a cursor over a range or a collection. Return
    /// the value and the block for a cursor without one.
    fn read_position(
        &mut self,
        cur: LocalId,
        source: &Ty,
        item: &Ty,
        span: Span,
    ) -> (LocalId, BlockId) {
        let field = |n| Place::local(cur).class_field(n);
        let some = self.b.new_block();
        let none = self.b.new_block();
        let kind = CursorKind::of(source);
        let available = if matches!(kind, CursorKind::Range { .. }) {
            Operand::Copy(field(2))
        } else {
            let check = self.b.test(
                BinaryOp::Lt,
                Operand::Copy(field(1)),
                Operand::Copy(field(2)),
                span,
            );
            Operand::move_local(check)
        };
        self.b.branch(available, some, none, span);
        self.b.switch_to_block(some);
        let item_mty = self.ctx.lower_ty(item);
        let value = self.b.new_temp(item_mty, Some("next_value".into()), span);
        if let CursorKind::Range { inclusive, kind } = kind {
            self.b.set(value, Operand::Copy(field(0)), span);
            let next = self.b.compute(
                int_kind_to_mir(kind),
                Rvalue::binary(
                    BinaryOp::WrapAdd,
                    Operand::copy_local(value),
                    int_const(kind, 1),
                ),
                span,
            );
            // A closed range may end at the maximum of its type. Use the value just yielded
            // to decide if another element exists before using its successor.
            self.b.assign(
                field(2),
                Rvalue::binary(
                    BinaryOp::Lt,
                    Operand::copy_local(if inclusive { value } else { next }),
                    Operand::Copy(field(1)),
                ),
                span,
            );
            self.b.set(field(0), Operand::move_local(next), span);
            return (value, none);
        }
        let index = self.b.save(Operand::Copy(field(1)), MirType::i64(), span);
        let read = |f: &mut Self, symbol| {
            let args = vec![Operand::Copy(field(0)), Operand::copy_local(index)];
            f.emit_runtime_call(symbol, args, Some(Place::local(value)), span);
        };
        let step = match kind {
            CursorKind::Dictionary => {
                let operands = vec![
                    Operand::Copy(field(0).index(index)),
                    Operand::Copy(field(3).index(index)),
                ];
                let kind = AggregateKind::Tuple;
                self.b
                    .assign(value, Rvalue::Aggregate { kind, operands }, span);
                Operand::const_i64(1)
            }
            CursorKind::Clusters => {
                read(self, symbols::RT_STRING_CLUSTER_AT);
                let len = self.cursor_call(
                    symbols::RT_STRING_BYTE_LEN,
                    vec![Operand::copy_local(value)],
                    MirType::i64(),
                    span,
                );
                Operand::move_local(len)
            }
            CursorKind::Bytes => {
                read(self, symbols::RT_STRING_BYTE_AT);
                Operand::const_i64(1)
            }
            CursorKind::Array | CursorKind::Range { .. } | CursorKind::Stream => {
                self.b
                    .set(value, Operand::Copy(field(0).index(index)), span);
                Operand::const_i64(1)
            }
        };
        // The test above found this position below the length of the
        // collection, and an element ends at most there.
        self.b.assign(
            field(1),
            Rvalue::binary(BinaryOp::WrapAdd, Operand::move_local(index), step),
            span,
        );
        (value, none)
    }

    /// Only fresh traversals can own work. A borrowed cursor never gains
    /// a close action, even if its implementation happens to be a stream.
    fn start_traversal(&mut self, source: Operand, ty: &Ty, span: Span) -> LocalId {
        if self.ctx.is_cursor(ty) {
            return self.cursor_temp(ty, source, span);
        }
        let scope = self.cursor_call(
            symbols::RT_SCOPE_BEGIN,
            vec![Operand::NULL],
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
        let advance = self.b.new_block();
        self.b.goto(header, span);
        self.b.switch_to_block(header);
        let built_in = cursor_source(&cursor_ty).filter(|source| !is_stream(source));
        let (value, done, optional) = match built_in {
            Some(source) => {
                let (value, done) = self.read_position(cur, source, &item, span);
                (value, done, None)
            }
            None => {
                let optional = self.pull_position(cur, &cursor_ty, &item, span);
                let (some, done) = self.b.branch_on_tag(optional, OPT_SOME_TAG, span);
                self.b.switch_to_block(some);
                let item_mty = self.ctx.lower_ty(&item);
                let payload = if item_mty.is_void() {
                    Operand::const_void()
                } else {
                    // The optional still owns its payload until it is dropped.
                    Operand::payload(optional, OPT_SOME_TAG)
                };
                let value = self.b.save_as("loop_item", payload, item_mty, span);
                self.b.storage_dead(optional, span);
                (value, done, Some(optional))
            }
        };
        let binding_depth = self.binding_depth();
        self.loop_stack.push(LoopFrame {
            binding_depth,
            continue_block: advance,
            break_block: done,
            cleanup_depth: self.cleanup_stack.len(),
        });
        self.bind_irrefutable_pattern(pattern, Place::local(value));
        self.b.storage_dead(value, span);
        self.lower_unused_block(body);
        self.leave_bindings(binding_depth, span);
        if self.is_live() {
            self.b.goto(advance, body.span);
        }
        self.loop_stack.pop();
        self.b.switch_to_block(advance);
        self.poll_loop_back_edge(header, span);
        self.b.switch_to_block(done);
        if let Some(optional) = optional {
            self.b.storage_dead(optional, span);
        }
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
        let callback = self.b.save(
            body,
            MirType::Closure {
                abi: crate::ClosureAbi::Outcome(None),
                params: vec![cursor_mty],
                ret: Box::new(result.clone()),
                is_send: false,
            },
            span,
        );
        let dest = self.result_slot(result, Some("with_cursor"), span);
        let result = self.call_closure_into(callback, vec![Operand::copy_local(cur)], dest, span);
        self.end_traversal(depth, cur, span);
        self.b.storage_dead(callback, span);
        result
    }
}
