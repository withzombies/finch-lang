//! Short-circuit scans over owned snapshots. The loop carries an index or a
//! byte offset, never a pointer into an array or a string across user code.

use finch_abi::{builtins::BuiltinId, symbols};
use finch_diagnostics::Span;
use finch_sema::{HirExpr, Ty, WellKnown};

use super::fn_lower::FnLowerer;
use super::types::{OPT_NONE_TAG, OPT_SOME_TAG};
use crate::ir::{
    AggregateKind, BinaryOp, BlockId, EnumId, LocalId, MirCallee, MirConst, MirType, Operand,
    Place, Rvalue,
};

#[derive(Clone, Copy)]
pub(super) enum Match {
    IndexOf,
    IndexWhere,
    Element,
    Split,
}

#[derive(Clone, Copy)]
pub(super) enum Search {
    Find { reverse: bool, result: Match },
    Offset { reverse: bool },
    Slice { suffix: bool, drop: bool },
    Compare { suffix: bool },
    Map,
    Filter,
    Sort,
}

impl Search {
    pub(super) fn for_method(id: WellKnown) -> Option<Self> {
        use Match::*;
        use WellKnown::*;
        Some(match id {
            ArrayFirstIndexOfMethod
            | ArrayFirstIndexOfInMethod
            | Utf8ViewFirstIndexOfMethod
            | Utf8ViewFirstIndexOfInMethod => Self::Find {
                reverse: false,
                result: IndexOf,
            },
            ArrayLastIndexOfMethod
            | ArrayLastIndexOfInMethod
            | Utf8ViewLastIndexOfMethod
            | Utf8ViewLastIndexOfInMethod => Self::Find {
                reverse: true,
                result: IndexOf,
            },
            ArrayFirstIndexWhereMethod
            | ArrayFirstIndexWhereInMethod
            | Utf8ViewFirstIndexWhereMethod
            | Utf8ViewFirstIndexWhereInMethod => Self::Find {
                reverse: false,
                result: IndexWhere,
            },
            ArrayLastIndexWhereMethod
            | ArrayLastIndexWhereInMethod
            | Utf8ViewLastIndexWhereMethod
            | Utf8ViewLastIndexWhereInMethod => Self::Find {
                reverse: true,
                result: IndexWhere,
            },
            ArrayFirstWhereMethod | StringFirstWhereMethod => Self::Find {
                reverse: false,
                result: Element,
            },
            ArrayLastWhereMethod | StringLastWhereMethod => Self::Find {
                reverse: true,
                result: Element,
            },
            ArraySplitOnceMethod => Self::Find {
                reverse: false,
                result: Split,
            },
            ArraySplitLastMethod => Self::Find {
                reverse: true,
                result: Split,
            },
            StringByteOffsetOfInMethod => Self::Offset { reverse: false },
            StringLastByteOffsetOfMethod | StringLastByteOffsetOfInMethod => {
                Self::Offset { reverse: true }
            }
            ArrayPrefixMethod => Self::Slice {
                suffix: false,
                drop: false,
            },
            ArraySuffixMethod => Self::Slice {
                suffix: true,
                drop: false,
            },
            ArrayDropFirstMethod => Self::Slice {
                suffix: false,
                drop: true,
            },
            ArrayDropLastMethod => Self::Slice {
                suffix: true,
                drop: true,
            },
            ArrayHasPrefixMethod => Self::Compare { suffix: false },
            ArrayHasSuffixMethod => Self::Compare { suffix: true },
            StringMapMethod => Self::Map,
            StringFilterMethod => Self::Filter,
            StringSortedMethod | StringSortedByMethod => Self::Sort,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Units {
    Array,
    Bytes,
    Clusters,
}

struct Scan<'b, 'a, 'pkg> {
    f: &'b mut FnLowerer<'a, 'pkg>,
    span: Span,
    units: Units,
    buffer: LocalId,
    length: LocalId,
    item: Ty,
}

impl FnLowerer<'_, '_> {
    pub(super) fn lower_search(
        &mut self,
        search: Search,
        receiver: Option<(Operand, Ty)>,
        args: &[HirExpr],
        result: &Ty,
        span: Span,
    ) -> Operand {
        let Some((value, ty)) = receiver else {
            return self.internal_error_operand("missing search receiver", result, span);
        };
        let recv_ty = self.lower_ty(&ty);
        let saved = self.b.new_temp(recv_ty, None, span);
        self.b.assign(saved, Rvalue::Use(value), span);
        let (units, buffer, item) = match &ty {
            Ty::Array(element) => (Units::Array, saved, (**element).clone()),
            Ty::Opaque { def, .. } if *def == WellKnown::Utf8View.def_id() => {
                let text = self.b.new_temp(MirType::String, None, span);
                self.b.assign(
                    text,
                    Rvalue::Use(Operand::Copy(Place::local(saved).field(0))),
                    span,
                );
                (Units::Bytes, text, Ty::u8())
            }
            Ty::String => (Units::Clusters, saved, Ty::String),
            _ => return self.internal_error_operand("invalid search receiver", result, span),
        };
        // Preserve source order, including potential suspension and early returns.
        let mut inputs = Vec::with_capacity(args.len());
        for arg in args {
            let op = self.lower_expr(arg);
            if !self.is_live() {
                return Operand::const_void();
            }
            let ty = self.lower_ty(&arg.ty);
            let local = self.b.new_temp(ty, None, arg.span);
            self.b.assign(local, Rvalue::Use(op), arg.span);
            inputs.push(local);
        }
        let length = self.b.new_temp(MirType::i64(), None, span);
        let symbol = if units == Units::Array {
            symbols::RT_ARRAY_LEN
        } else {
            symbols::RT_STRING_BYTE_LEN
        };
        self.emit_runtime_call(
            symbol,
            vec![Operand::copy_local(buffer)],
            Some(Place::local(length)),
            span,
        );
        let mut scan = Scan {
            f: self,
            span,
            units,
            buffer,
            length,
            item,
        };
        let arg = inputs.first().copied();
        let range = inputs.get(1).copied();
        match (search, arg) {
            (
                Search::Find {
                    reverse,
                    result: output,
                },
                Some(test),
            ) => scan.find(reverse, output, test, range, result),
            (Search::Offset { reverse }, Some(needle)) => {
                scan.offset(reverse, needle, range, result)
            }
            (Search::Slice { suffix, drop }, _) => scan.ends(suffix, drop, arg),
            (Search::Compare { suffix }, Some(other)) => scan.compare_end(suffix, other),
            (Search::Map | Search::Filter, Some(_)) | (Search::Sort, _) => {
                scan.transform(search, arg, result)
            }
            _ => scan
                .f
                .internal_error_operand("missing search argument", result, span),
        }
    }
}

impl Scan<'_, '_, '_> {
    fn temp(&mut self, ty: MirType, value: Rvalue) -> LocalId {
        let id = self.f.b.new_temp(ty, None, self.span);
        self.f.b.assign(id, value, self.span);
        id
    }

    fn number(&mut self, value: Operand) -> LocalId {
        self.temp(MirType::i64(), Rvalue::Use(value))
    }

    fn arithmetic(&mut self, op: BinaryOp, lhs: Operand, rhs: Operand) -> LocalId {
        self.temp(MirType::i64(), Rvalue::BinaryOp { op, lhs, rhs })
    }

    fn branch(&mut self, op: BinaryOp, lhs: Operand, rhs: Operand, yes: BlockId, no: BlockId) {
        let condition = self.temp(MirType::Bool, Rvalue::BinaryOp { op, lhs, rhs });
        self.f.b.switch_int(
            Operand::move_local(condition),
            vec![(1, yes)],
            no,
            self.span,
        );
    }

    fn skip_if(&mut self, op: BinaryOp, lhs: Operand, rhs: Operand, exit: BlockId) {
        let next = self.f.b.new_block();
        self.branch(op, lhs, rhs, exit, next);
        self.f.b.switch_to_block(next);
    }

    fn call(&mut self, target: MirCallee, args: Vec<Operand>, ty: MirType) -> LocalId {
        let result = self.f.b.new_temp(ty, None, self.span);
        let next = self.f.b.new_block();
        let cancel =
            matches!(target, MirCallee::Closure(_)).then(|| self.f.make_cancel_block(self.span));
        self.f.b.call(
            target,
            args,
            Some(Place::local(result)),
            next,
            None,
            cancel,
            false,
            self.span,
        );
        self.f.b.switch_to_block(next);
        result
    }

    fn bounds(&mut self, range: Option<LocalId>) -> (LocalId, LocalId) {
        if let Some(bounds) = range {
            let lo = self.number(Operand::Copy(Place::local(bounds).field(0)));
            let hi = self.number(Operand::Copy(Place::local(bounds).field(1)));
            (lo, hi)
        } else {
            (self.number(Operand::const_i64(0)), self.length)
        }
    }

    fn none(&mut self, ty: &Ty) -> Option<(LocalId, EnumId)> {
        let MirType::Enum(enum_id) = self.f.lower_ty(ty) else {
            return None;
        };
        let out = self
            .f
            .b
            .new_local(MirType::Enum(enum_id), true, None, self.span);
        self.f.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id,
                    tag: OPT_NONE_TAG,
                },
                operands: vec![],
            },
            self.span,
        );
        Some((out, enum_id))
    }

    fn some(&mut self, out: LocalId, enum_id: EnumId, value: Operand) {
        self.f.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id,
                    tag: OPT_SOME_TAG,
                },
                operands: vec![value],
            },
            self.span,
        );
    }

    fn offset(
        &mut self,
        reverse: bool,
        needle: LocalId,
        range: Option<LocalId>,
        ty: &Ty,
    ) -> Operand {
        let (lo, hi) = self.bounds(range);
        let Some((out, enum_id)) = self.none(ty) else {
            return self.f.internal_error_operand(
                "string search must return an optional",
                ty,
                self.span,
            );
        };
        let offset = self.call(
            MirCallee::Builtin(BuiltinId::rt_text_find),
            vec![
                Operand::copy_local(self.buffer),
                Operand::copy_local(needle),
                Operand::copy_local(lo),
                Operand::copy_local(hi),
                Operand::const_bool(reverse),
            ],
            MirType::i64(),
        );
        let done = self.f.b.new_block();
        self.skip_if(
            BinaryOp::Lt,
            Operand::copy_local(offset),
            Operand::const_i64(0),
            done,
        );
        self.some(out, enum_id, Operand::move_local(offset));
        self.f.b.goto(done, self.span);
        self.f.b.switch_to_block(done);
        Operand::move_local(out)
    }

    fn array_slice(&mut self, start: Operand, end: Operand) -> LocalId {
        let item_ty = self.f.lower_ty(&self.item);
        self.call(
            MirCallee::runtime(symbols::RT_ARRAY_SLICE),
            vec![Operand::copy_local(self.buffer), start, end],
            MirType::array(item_ty),
        )
    }

    fn split(&mut self, index: LocalId) -> Operand {
        let next = self.arithmetic(
            BinaryOp::Add,
            Operand::copy_local(index),
            Operand::const_i64(1),
        );
        let left = self.array_slice(Operand::const_i64(0), Operand::copy_local(index));
        let right = self.array_slice(Operand::move_local(next), Operand::copy_local(self.length));
        let array = MirType::array(self.f.lower_ty(&self.item));
        let pair = self.temp(
            MirType::Tuple(vec![array.clone(), array]),
            Rvalue::Aggregate {
                kind: AggregateKind::Tuple,
                operands: vec![Operand::move_local(left), Operand::move_local(right)],
            },
        );
        Operand::move_local(pair)
    }

    fn equal(&mut self, a: LocalId, b: LocalId) -> LocalId {
        let cancel =
            (!self.f.cleanup_stack.is_empty()).then(|| self.f.make_cancel_block(self.span));
        self.f.ctx.emit_value_equals(
            &mut self.f.b,
            Place::local(a),
            Place::local(b),
            &self.item,
            cancel,
            self.span,
        )
    }

    /// A direct scalar comparison cannot call Finch code. Check once
    /// per small block in that case, keeping every callback and custom
    /// equality on the ordinary per-iteration cancellation path. The
    /// cursor advances by one in either direction, even for subranges.
    fn next_comparison(&mut self, index: LocalId, header: BlockId) {
        const SCALARS_PER_POLL: i64 = 64;
        if self.item.has_scalar_equality() && self.f.b.func().is_cancellable {
            let offset = self.arithmetic(
                BinaryOp::BitAnd,
                Operand::copy_local(index),
                Operand::const_i64(SCALARS_PER_POLL - 1),
            );
            let poll = self.f.b.new_block();
            self.f.b.switch_int(
                Operand::move_local(offset),
                vec![(0, poll)],
                header,
                self.span,
            );
            self.f.b.switch_to_block(poll);
        }
        self.f.poll_loop_back_edge(header, self.span);
    }

    fn cluster(&mut self, offset: LocalId, reverse: bool) -> (LocalId, LocalId) {
        let target = if reverse {
            MirCallee::Builtin(BuiltinId::rt_text_previous_cluster)
        } else {
            MirCallee::runtime(symbols::RT_STRING_CLUSTER_AT)
        };
        let text = self.call(
            target,
            vec![
                Operand::copy_local(self.buffer),
                Operand::copy_local(offset),
            ],
            MirType::String,
        );
        let width = self.call(
            MirCallee::runtime(symbols::RT_STRING_BYTE_LEN),
            vec![Operand::copy_local(text)],
            MirType::i64(),
        );
        (text, width)
    }

    /// The header tests for exhaustion before moving backwards. For arrays
    /// and bytes, a descending cursor is the exclusive upper bound. For
    /// graphemes the equivalent stride is the returned cluster's byte count.
    fn find(
        &mut self,
        reverse: bool,
        result: Match,
        test: LocalId,
        range: Option<LocalId>,
        ty: &Ty,
    ) -> Operand {
        let span = self.span;
        let (lo, hi) = self.bounds(range);
        let Some((out, enum_id)) = self.none(ty) else {
            return self
                .f
                .internal_error_operand("search must return an optional", ty, span);
        };
        let done = self.f.b.new_block();
        if range.is_some() {
            self.skip_if(
                BinaryOp::Lt,
                Operand::copy_local(lo),
                Operand::const_i64(0),
                done,
            );
            self.skip_if(
                BinaryOp::Lt,
                Operand::copy_local(hi),
                Operand::copy_local(lo),
                done,
            );
            self.skip_if(
                BinaryOp::Gt,
                Operand::copy_local(hi),
                Operand::copy_local(self.length),
                done,
            );
        }
        let index = self.f.b.new_local(MirType::i64(), true, None, span);
        self.f.b.assign(
            index,
            Rvalue::Use(Operand::copy_local(if reverse { hi } else { lo })),
            span,
        );
        let header = self.f.b.new_block();
        self.f.b.goto(header, span);
        self.f.b.switch_to_block(header);
        if reverse {
            self.skip_if(
                BinaryOp::Le,
                Operand::copy_local(index),
                Operand::copy_local(lo),
                done,
            );
            if self.units != Units::Clusters {
                self.f.b.assign(
                    index,
                    Rvalue::BinaryOp {
                        op: BinaryOp::Sub,
                        lhs: Operand::copy_local(index),
                        rhs: Operand::const_i64(1),
                    },
                    span,
                );
            }
        } else {
            self.skip_if(
                BinaryOp::Ge,
                Operand::copy_local(index),
                Operand::copy_local(hi),
                done,
            );
        }
        let (item, step) = match self.units {
            Units::Array => {
                let ty = self.f.lower_ty(&self.item);
                let elem = self.temp(
                    ty,
                    Rvalue::Use(Operand::Copy(Place::local(self.buffer).index(index))),
                );
                (elem, Operand::const_i64(1))
            }
            Units::Bytes => {
                let byte = self.call(
                    MirCallee::runtime(symbols::RT_STRING_BYTE_AT),
                    vec![Operand::copy_local(self.buffer), Operand::copy_local(index)],
                    MirType::u8(),
                );
                (byte, Operand::const_i64(1))
            }
            Units::Clusters => {
                let (cluster, width) = self.cluster(index, reverse);
                (cluster, Operand::move_local(width))
            }
        };
        let matched = match result {
            Match::IndexOf | Match::Split => self.equal(item, test),
            Match::IndexWhere | Match::Element => self.call(
                MirCallee::Closure(Place::local(test)),
                vec![Operand::copy_local(item)],
                MirType::Bool,
            ),
        };
        let hit = self.f.b.new_block();
        let advance = self.f.b.new_block();
        self.f
            .b
            .switch_int(Operand::move_local(matched), vec![(1, hit)], advance, span);
        self.f.b.switch_to_block(hit);
        let value = match result {
            Match::Element => Operand::move_local(item),
            Match::IndexWhere | Match::IndexOf => Operand::copy_local(index),
            Match::Split => self.split(index),
        };
        self.some(out, enum_id, value);
        self.f.b.goto(done, span);

        self.f.b.switch_to_block(advance);
        if !reverse || self.units == Units::Clusters {
            let op = if reverse {
                BinaryOp::Sub
            } else {
                BinaryOp::Add
            };
            self.f.b.assign(
                index,
                Rvalue::BinaryOp {
                    op,
                    lhs: Operand::copy_local(index),
                    rhs: step,
                },
                span,
            );
        }
        match result {
            Match::IndexOf | Match::Split => self.next_comparison(index, header),
            Match::IndexWhere | Match::Element => self.f.poll_loop_back_edge(header, span),
        }
        self.f.b.switch_to_block(done);
        Operand::move_local(out)
    }

    fn ends(&mut self, suffix: bool, drop: bool, arg: Option<LocalId>) -> Operand {
        let span = self.span;
        let count = self.f.b.new_local(MirType::i64(), true, None, span);
        self.f.b.assign(
            count,
            Rvalue::Use(arg.map_or(Operand::const_i64(1), Operand::copy_local)),
            span,
        );
        let zero = self.f.b.new_block();
        let upper = self.f.b.new_block();
        let all = self.f.b.new_block();
        let clamped = self.f.b.new_block();
        self.branch(
            BinaryOp::Lt,
            Operand::copy_local(count),
            Operand::const_i64(0),
            zero,
            upper,
        );
        self.f.b.switch_to_block(zero);
        self.f
            .b
            .assign(count, Rvalue::Use(Operand::const_i64(0)), span);
        self.f.b.goto(clamped, span);
        self.f.b.switch_to_block(upper);
        self.branch(
            BinaryOp::Gt,
            Operand::copy_local(count),
            Operand::copy_local(self.length),
            all,
            clamped,
        );
        self.f.b.switch_to_block(all);
        self.f
            .b
            .assign(count, Rvalue::Use(Operand::copy_local(self.length)), span);
        self.f.b.goto(clamped, span);
        self.f.b.switch_to_block(clamped);

        let boundary = if suffix {
            self.arithmetic(
                BinaryOp::Sub,
                Operand::copy_local(self.length),
                Operand::copy_local(count),
            )
        } else {
            count
        };
        if suffix == drop {
            Operand::move_local(
                self.array_slice(Operand::const_i64(0), Operand::copy_local(boundary)),
            )
        } else {
            Operand::move_local(self.array_slice(
                Operand::copy_local(boundary),
                Operand::copy_local(self.length),
            ))
        }
    }

    /// Compare on the receiver itself. Materializing a candidate prefix or
    /// suffix here would allocate, and would delay the first mismatch.
    fn compare_end(&mut self, suffix: bool, other: LocalId) -> Operand {
        let span = self.span;
        let len = self.call(
            MirCallee::runtime(symbols::RT_ARRAY_LEN),
            vec![Operand::copy_local(other)],
            MirType::i64(),
        );
        let done = self.f.b.new_block();
        let out = self.f.b.new_local(MirType::Bool, true, None, span);
        self.f
            .b
            .assign(out, Rvalue::Use(Operand::const_bool(false)), span);
        self.skip_if(
            BinaryOp::Gt,
            Operand::copy_local(len),
            Operand::copy_local(self.length),
            done,
        );
        let base = if suffix {
            self.arithmetic(
                BinaryOp::Sub,
                Operand::copy_local(self.length),
                Operand::copy_local(len),
            )
        } else {
            self.number(Operand::const_i64(0))
        };
        let i = self.f.b.new_local(MirType::i64(), true, None, span);
        self.f.b.assign(i, Rvalue::Use(Operand::const_i64(0)), span);
        let header = self.f.b.new_block();
        let success = self.f.b.new_block();
        self.f.b.goto(header, span);
        self.f.b.switch_to_block(header);
        self.skip_if(
            BinaryOp::Ge,
            Operand::copy_local(i),
            Operand::copy_local(len),
            success,
        );
        let index = self.arithmetic(
            BinaryOp::Add,
            Operand::copy_local(base),
            Operand::copy_local(i),
        );
        let item = self.f.lower_ty(&self.item);
        let lhs = self.temp(
            item.clone(),
            Rvalue::Use(Operand::Copy(Place::local(self.buffer).index(index))),
        );
        let rhs = self.temp(
            item,
            Rvalue::Use(Operand::Copy(Place::local(other).index(i))),
        );
        let matches = self.equal(lhs, rhs);
        let advance = self.f.b.new_block();
        self.f
            .b
            .switch_int(Operand::move_local(matches), vec![(1, advance)], done, span);
        self.f.b.switch_to_block(advance);
        self.f.b.assign(
            i,
            Rvalue::BinaryOp {
                op: BinaryOp::Add,
                lhs: Operand::copy_local(i),
                rhs: Operand::const_i64(1),
            },
            span,
        );
        self.next_comparison(i, header);
        self.f.b.switch_to_block(success);
        self.f
            .b
            .assign(out, Rvalue::Use(Operand::const_bool(true)), span);
        self.f.b.goto(done, span);
        self.f.b.switch_to_block(done);
        Operand::move_local(out)
    }

    /// Visit the original cluster boundaries once. Filter keeps complete
    /// clusters and joins them once at the end. Sort reuses the array sort.
    fn transform(&mut self, method: Search, callback: Option<LocalId>, ty: &Ty) -> Operand {
        let span = self.span;
        let result = self.f.resolve_ty(ty);
        let elem = match &result {
            Ty::Array(elem) => self.f.lower_ty(elem),
            _ => MirType::String,
        };
        let array_ty = MirType::array(elem.clone());
        let out = self.f.b.new_local(array_ty.clone(), true, None, span);
        self.f.b.assign(
            out,
            Rvalue::Use(Operand::Const(MirConst::EmptyBuffer(array_ty.clone()))),
            span,
        );
        let index = self.f.b.new_local(MirType::i64(), true, None, span);
        self.f
            .b
            .assign(index, Rvalue::Use(Operand::const_i64(0)), span);
        let header = self.f.b.new_block();
        let advance = self.f.b.new_block();
        let done = self.f.b.new_block();
        self.f.b.goto(header, span);
        self.f.b.switch_to_block(header);
        self.skip_if(
            BinaryOp::Ge,
            Operand::copy_local(index),
            Operand::copy_local(self.length),
            done,
        );
        let (cluster, width) = self.cluster(index, false);
        let item = match (method, callback) {
            (Search::Map, Some(f)) => self.call(
                MirCallee::Closure(Place::local(f)),
                vec![Operand::move_local(cluster)],
                elem,
            ),
            (Search::Filter, Some(f)) => {
                let keep = self.call(
                    MirCallee::Closure(Place::local(f)),
                    vec![Operand::copy_local(cluster)],
                    MirType::Bool,
                );
                let push = self.f.b.new_block();
                self.f
                    .b
                    .switch_int(Operand::move_local(keep), vec![(1, push)], advance, span);
                self.f.b.switch_to_block(push);
                cluster
            }
            _ => cluster,
        };
        let appended = self.call(
            MirCallee::runtime(symbols::RT_ARRAY_PUSH),
            vec![
                Operand::move_local(out),
                Operand::move_local(item),
                Operand::Const(MirConst::NullPtr),
            ],
            array_ty,
        );
        self.f
            .b
            .assign(out, Rvalue::Use(Operand::move_local(appended)), span);
        self.f.b.goto(advance, span);
        self.f.b.switch_to_block(advance);
        self.f.b.assign(
            index,
            Rvalue::BinaryOp {
                op: BinaryOp::Add,
                lhs: Operand::copy_local(index),
                rhs: Operand::move_local(width),
            },
            span,
        );
        self.f.poll_loop_back_edge(header, span);
        self.f.b.switch_to_block(done);
        match method {
            Search::Filter => {
                let empty = Operand::Const(MirConst::EmptyBuffer(MirType::String));
                Operand::move_local(self.call(
                    MirCallee::runtime("rt_array_join_strings"),
                    vec![Operand::move_local(out), empty],
                    MirType::String,
                ))
            }
            Search::Sort => self.f.emit_sorted(out, &Ty::String, callback, span),
            _ => Operand::move_local(out),
        }
    }
}
