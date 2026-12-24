//! Streams and the sources that convert to one.

use finch_abi::symbols::*;
use finch_diagnostics::Span;
use finch_sema::{HirExpr, IntKind, Ty, WellKnown};

use super::super::fn_lower::FnLowerer;
use super::super::iteration::walked_range;
use super::super::types::{RES_ERR_TAG, RES_OK_TAG, int_const};
use crate::ir::{LocalId, MirCallee, MirType, Operand, Place, Rvalue};

/// The runtime function behind an operation on a stream. Arrays, sets and
/// ranges convert to one first.
pub(super) fn operation(wk: WellKnown) -> Option<&'static str> {
    use WellKnown::*;
    Some(match wk {
        StreamBufferMethod | ArrayBufferMethod => RT_STREAM_BUFFER,
        StreamLatestMethod | ArrayLatestMethod => RT_STREAM_LATEST,
        StreamToArrayMethod => RT_STREAM_TO_ARRAY,
        StreamMapMethod | StreamTryMapMethod => RT_STREAM_MAP,
        StreamFilterMethod => RT_STREAM_FILTER,
        StreamBatchedMethod | StreamBatchedTimedMethod => RT_STREAM_BATCHED,
        StreamParMapMethod
        | StreamParMapOrderedMethod
        | StreamTryParMapMethod
        | StreamTryParMapOrderedMethod => RT_STREAM_PAR_MAP,
        StreamParEachMethod => RT_STREAM_PAR_EACH,
        StreamParReduceMethod => RT_STREAM_PAR_REDUCE,
        _ => return None,
    })
}

fn first_argument(ty: &Ty) -> Ty {
    match ty {
        Ty::Opaque { args, .. } => args.first().cloned().unwrap_or(Ty::Void),
        _ => Ty::Void,
    }
}

impl FnLowerer<'_, '_> {
    pub(super) fn lower_stream_operation(
        &mut self,
        wk: WellKnown,
        symbol: &str,
        (value, ty): (Operand, Ty),
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Option<Operand> {
        use WellKnown::*;
        let mut operands = self.eval_call(wk, Vec::new(), args)?;
        if wk == StreamBatchedMethod {
            operands.push(Operand::const_i64(-1));
        }
        if matches!(
            wk,
            StreamTryMapMethod | StreamTryParMapMethod | StreamTryParMapOrderedMethod
        ) {
            let callback = operands.pop()?;
            let callback_ty = self.resolve_ty(&args.last()?.ty);
            let source = first_argument(&self.resolve_ty(&ty));
            let result = first_argument(&self.resolve_ty(ret_ty));
            operands.push(self.skip_errors(callback, &callback_ty, &source, &result, span));
        }
        if symbol == RT_STREAM_PAR_MAP {
            let ordered = matches!(wk, StreamParMapOrderedMethod | StreamTryParMapOrderedMethod);
            operands.insert(2, Operand::const_bool(ordered));
        }
        operands.insert(0, self.open_stream(value, &ty, span));
        Some(self.call_runtime(symbol, operands, ret_ty, span))
    }

    /// `chain`, `merge` and `zip` of two sources.
    pub(super) fn join_streams(
        &mut self,
        symbol: &str,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Option<Operand> {
        let values = self.eval_all(Vec::new(), args)?;
        let streams = values
            .into_iter()
            .zip(args)
            .map(|(value, arg)| self.open_stream(value, &arg.ty, span))
            .collect();
        Some(self.call_runtime(symbol, streams, ret_ty, span))
    }

    pub(super) fn merge_all(
        &mut self,
        sources: &HirExpr,
        ret_ty: &Ty,
        span: Span,
    ) -> Option<Operand> {
        let mut streams = self.eval(sources)?;
        let Ty::Array(source) = self.resolve_ty(&sources.ty) else {
            self.emit_internal_error("expected an array of sources", span);
            return None;
        };
        if !matches!(&*source, Ty::Opaque { def, .. } if *def == WellKnown::Stream.def_id()) {
            let (array, item) = self.save_array(streams, &source, span);
            let stream = first_argument(&self.resolve_ty(ret_ty));
            let stream = MirType::stream(self.ctx.lower_ty(&stream));
            let converted = self.empty_buffer(MirType::array(stream), span);
            self.each(array, item, span, |f, _, item| {
                let stream = f.open_stream(Operand::move_local(item), &source, span);
                f.push_array_item(converted, stream, span);
                Some(())
            })?;
            streams = Operand::move_local(converted);
        }
        Some(self.call_runtime(RT_STREAM_MERGE_ARRAY, vec![streams], ret_ty, span))
    }

    /// Make a stream from any source that `for` accepts. This is the only
    /// place in the compiler that converts one. The runtime reads arrays, sets and ranges
    /// itself. Every other source supplies a cursor.
    pub(super) fn open_stream(&mut self, value: Operand, ty: &Ty, span: Span) -> Operand {
        let ty = self.resolve_ty(ty);
        let range = walked_range(&ty).zip(ty.range_element());
        let (symbol, element, operands) = match (&ty, range) {
            (Ty::Array(element), _) => (RT_STREAM_FROM_ARRAY, element.as_ref(), vec![value]),
            (Ty::Set(element), _) => (RT_STREAM_FROM_SET, element.as_ref(), vec![value]),
            (_, Some(((closed, kind), element))) => {
                let range = self.ctx.lower_ty(&ty);
                let range = self.b.save(value, range, span);
                let [low, high] = [0, 1].map(|end| {
                    let position = self.range_position(Operand::field(range, end), kind, span);
                    Operand::move_local(position)
                });
                let bounds = vec![
                    low,
                    high,
                    Operand::const_bool(closed),
                    int_const(IntKind::UInt8, i128::from(kind.bits())),
                    Operand::const_bool(kind.is_signed()),
                ];
                (RT_STREAM_FROM_RANGE, element, bounds)
            }
            _ => return self.stream_positions(value, &ty, span),
        };
        let stream = MirType::stream(self.ctx.lower_ty(element));
        Operand::move_local(self.b.runtime_value(symbol, operands, stream, span))
    }

    /// Turn `(T) -> Result<U, E>` into a closure from `Result<T, E>` that
    /// passes an error on without calling the original.
    fn skip_errors(
        &mut self,
        callback: Operand,
        callback_ty: &Ty,
        source: &Ty,
        result: &Ty,
        span: Span,
    ) -> Operand {
        let callback_mir = self.ctx.lower_ty(callback_ty);
        let input = self.ctx.lower_ty(source);
        let output = self.ctx.lower_ty(result);
        let (MirType::Enum(output_id), Ty::Result { ok, err }) = (&output, source) else {
            self.emit_internal_error("expected a stream of results", span);
            return callback;
        };
        let output_id = *output_id;
        let (ok, err) = (self.ctx.lower_ty(ok), self.ctx.lower_ty(err));

        let env = self
            .ctx
            .ensure_closure_env_class(std::slice::from_ref(&callback_mir));
        let params = vec![
            (Some("_env".into()), MirType::Class(env), span),
            (Some("res".into()), input, span),
        ];
        let symbol = format!("$try_map_wrap_{}", self.ctx.fresh_synthetic_id());
        let func = self.ctx.reserve_func(symbol, params, output, span);
        let mut b = self.ctx.take_builder(func);
        b.func_mut().is_cancellable = true;
        let env = LocalId::new(1);
        let item = LocalId::new(2);
        let (succeeded, failed) = b.branch_on_tag(item, RES_OK_TAG, span);

        b.switch_to_block(failed);
        let error = b.save(Operand::payload(item, RES_ERR_TAG), err, span);
        b.return_variant(
            output_id,
            RES_ERR_TAG,
            vec![Operand::move_local(error)],
            span,
        );

        b.switch_to_block(succeeded);
        let value = b.save(Operand::payload(item, RES_OK_TAG), ok, span);
        let original = Operand::Copy(Place::local(env).class_field(0));
        let original = b.save(original, callback_mir, span);
        b.call_finch(
            MirCallee::Closure(Place::local(original)),
            vec![Operand::move_local(value)],
            Some(Place::local(LocalId::RETURN_PLACE)),
            None,
            span,
        );
        b.ret(span);
        self.ctx.module.functions[func.index()] = b.finish();

        let ty = Ty::func(vec![source.clone()], result.clone());
        let ty = self.ctx.lower_ty(&ty);
        let captures = vec![callback];
        let wrapped = self
            .b
            .compute(ty, Rvalue::AllocClosure { func, captures }, span);
        Operand::move_local(wrapped)
    }
}
