//! Operations that are one runtime call.
//!
//! The receiver and the arguments are passed in source order. The return type
//! of the declaration is the type of the result, and a call that can park the
//! task has a cancellation edge.

use finch_abi::symbols::*;
use finch_diagnostics::Span;
use finch_sema::{HirExpr, Ty, WellKnown};

use super::super::fn_lower::FnLowerer;
use crate::ir::{MirCallee, Operand, Place};

/// The runtime function behind a method or function that needs nothing else.
pub(super) fn plain(wk: WellKnown) -> Option<&'static str> {
    use WellKnown::*;
    Some(match wk {
        StringFromUtf8Method => RT_STRING_FROM_UTF8_ARRAY,
        StringFromUtf8LossyMethod => RT_STRING_FROM_UTF8_LOSSY_ARRAY,
        StringPrefixMethod => RT_STRING_PREFIX,
        StringSuffixMethod => RT_STRING_SUFFIX,
        StringDropFirstMethod => RT_STRING_DROP_FIRST,
        StringDropLastMethod => RT_STRING_DROP_LAST,
        StringHasPrefixMethod => RT_STRING_HAS_PREFIX,
        StringHasSuffixMethod => RT_STRING_HAS_SUFFIX,
        StringContainsMethod => RT_STRING_CONTAINS,
        StringByteOffsetOfMethod => RT_STRING_BYTE_OFFSET_OF,
        StringTrimmedMethod => RT_STRING_TRIMMED,
        StringLowercasedMethod => RT_STRING_LOWERCASED,
        StringUppercasedMethod => RT_STRING_UPPERCASED,
        StringReplacingMethod => RT_STRING_REPLACING,
        StringSplitSeparatorMethod => RT_STRING_SPLIT,
        StringLinesMethod => RT_STRING_LINES,
        StringRepeatingMethod => RT_STRING_REPEATING,

        ArrayJoinMethod => RT_ARRAY_JOIN_STRINGS,
        ArrayParEachMethod => RT_ARRAY_PAR_EACH,
        ArrayParReduceMethod => RT_ARRAY_PAR_REDUCE,
        DictContainsKeyMethod => RT_DICT_CONTAINS_KEY,
        DictKeysMethod => RT_DICT_KEYS_ARRAY,
        DictValuesMethod => RT_DICT_VALUES_ARRAY,
        SetContainsMethod => RT_SET_CONTAINS,
        SetIntersectionMethod => RT_SET_INTERSECTION,
        SetIsSubsetOfMethod => RT_SET_IS_SUBSET,
        SetIsDisjointWithMethod => RT_SET_IS_DISJOINT,
        SetToArrayMethod => RT_SET_TO_ARRAY,

        Atomic => RT_ATOMIC_NEW,
        AtomicReadMethod => RT_ATOMIC_READ,
        AtomicAddMethod => RT_ATOMIC_ADD,
        AtomicFetchAddMethod => RT_ATOMIC_FETCH_ADD,
        Semaphore => RT_SEMAPHORE_NEW,
        SemaphoreAcquireMethod => RT_SEMAPHORE_ACQUIRE,
        SemaphoreReleaseMethod => RT_SEMAPHORE_RELEASE,
        Cancellation => RT_CANCELLATION_NEW,
        CancellationCancelMethod => RT_CANCELLATION_CANCEL,
        CancellationIsCancelledMethod => RT_CANCELLATION_IS_CANCELLED,
        ChannelRecvMethod => RT_CHANNEL_RECV,

        PoolCtor => RT_POOL_NEW,
        PoolLimitMethod => RT_POOL_LIMIT,
        SignalRegister => RT_SIGNAL_REGISTER,
        TaskScopedBind => RT_TASK_BIND,
        TaskScopedRead => RT_TASK_READ,
        TasksParRace => RT_TASKS_PAR_RACE,
        TasksWithTimeout => RT_SCOPE_WITH_TIMEOUT,
        TasksWithCancellation => RT_TASKS_WITH_CANCELLATION_RUN,

        StreamFromPull => RT_STREAM_FROM_PULL,
        StreamsWorklist => RT_STREAM_WORKLIST,
        FeederPushMethod => RT_FEEDER_PUSH,
        FeederPushAllMethod => RT_FEEDER_PUSH_ALL,
        FeederCloseMethod => RT_FEEDER_CLOSE,

        ListenerBindMethod => RT_FINCH_LISTENER_BIND,
        ListenerAcceptMethod => RT_FINCH_LISTENER_ACCEPT,
        ListenerLocalPortMethod => RT_FINCH_LISTENER_LOCAL_PORT,
        ListenerLocalEndpoint => RT_FINCH_LISTENER_LOCAL_ENDPOINT,
        ListenerCloseMethod => RT_FINCH_LISTENER_CLOSE,
        UdpBind => RT_FINCH_UDP_BIND,
        UdpConnect => RT_FINCH_UDP_CONNECT,
        UdpLocal => RT_FINCH_UDP_LOCAL,
        UdpPeer => RT_FINCH_UDP_PEER,
        UdpSend => RT_FINCH_UDP_SEND,
        UdpSendTo => RT_FINCH_UDP_SEND_TO,
        UdpReceive => RT_FINCH_UDP_RECEIVE,
        UdpReceiveMany => RT_FINCH_UDP_RECEIVE_MANY,
        UdpSetBuffer => RT_FINCH_UDP_SET_BUFFER,
        UdpBuffer => RT_FINCH_UDP_BUFFER,
        UdpDropped => RT_FINCH_UDP_DROPPED,
        UdpClose => RT_FINCH_UDP_CLOSE,
        SocketConnectMethod => RT_FINCH_SOCKET_CONNECT,
        SocketConnectHostMethod => RT_FINCH_SOCKET_CONNECT_HOST,
        SocketPeerEndpointMethod => RT_FINCH_SOCKET_PEER_ENDPOINT,
        SocketReadMethod => RT_FINCH_SOCKET_READ,
        SocketReadByteMethod => RT_FINCH_SOCKET_READ_BYTE,
        SocketReadLineMethod => RT_FINCH_SOCKET_READ_LINE,
        SocketWriteAllMethod => RT_FINCH_SOCKET_WRITE_ALL,
        SocketWriteBytesMethod => RT_FINCH_SOCKET_WRITE_BYTES,
        SocketFinishMethod => RT_FINCH_SOCKET_FINISH,
        SocketIsQuietMethod => RT_FINCH_SOCKET_IS_QUIET,
        SocketUnconfirmedBytesMethod => RT_FINCH_SOCKET_UNCONFIRMED,
        SocketCloseMethod => RT_FINCH_SOCKET_CLOSE,
        SocketResetMethod => RT_FINCH_SOCKET_RESET,
        FileOpenMethod => RT_FINCH_FILE_OPEN,
        FileOpenReadOnlyMethod => RT_FINCH_FILE_OPEN_READ_ONLY,
        FileReadLineMethod => RT_FINCH_FILE_READ_LINE,
        FileReadAllMethod => RT_FINCH_FILE_READ_ALL,
        FileWriteAllMethod => RT_FINCH_FILE_WRITE_ALL,
        FileWriteBytesMethod => RT_FINCH_FILE_WRITE_BYTES,
        FileReaderMethod => RT_FINCH_FILE_READER,
        FileReaderAtMethod => RT_FINCH_FILE_READER_AT,
        FileSizeMethod => RT_FINCH_FILE_SIZE,
        FileCloseMethod => RT_FINCH_FILE_CLOSE,
        // The same handle as `File`, without the operations that use its position.
        SharedFileOpen => RT_FINCH_FILE_OPEN_READ_ONLY,
        SharedFileReader => RT_FINCH_FILE_READER_AT,
        SharedFileSize => RT_FINCH_FILE_SIZE,
        ReaderReadLineMethod => RT_FINCH_READER_READ_LINE,
        ReaderReadBytesMethod => RT_FINCH_READER_READ_BYTES,
        _ => return None,
    })
}

/// Native calls with a `time.Duration` among their parameters.
fn takes_duration(wk: WellKnown) -> bool {
    use WellKnown::*;
    matches!(
        wk,
        TasksSleep | TasksWithTimeout | StreamBatchedTimedMethod | SocketConnectHostMethod
    )
}

/// The checker omits the default arguments of built-in functions. Return the
/// number of parameters, how many callbacks follow the last default and its
/// value.
fn defaults(wk: WellKnown) -> Option<(usize, usize, i64)> {
    use WellKnown::*;
    Some(match wk {
        StringDropFirstMethod | StringDropLastMethod => (1, 0, 1),
        // The runtime reads a negative time as no limit.
        StreamBatchedMethod => (2, 0, -1),
        ArrayParMapMethod | ArrayParMapOrderedMethod => (2, 1, 0),
        ArrayParEachMethod | StreamParEachMethod => (2, 1, 0),
        ArrayParReduceMethod | StreamParReduceMethod => (4, 3, 0),
        StreamParMapMethod
        | StreamParMapOrderedMethod
        | StreamTryParMapMethod
        | StreamTryParMapOrderedMethod => (3, 1, 0),
        StreamsWorklist => (4, 1, 0),
        StreamsWorklistDedup => (5, 1, 0),
        _ => return None,
    })
}

impl FnLowerer<'_, '_> {
    /// Evaluate an expression. `None` means that it diverged.
    pub(in crate::lower_hir) fn eval(&mut self, expr: &HirExpr) -> Option<Operand> {
        let value = self.lower_expr(expr);
        self.is_live().then_some(value)
    }

    /// Append the values of `args` in source order.
    pub(in crate::lower_hir) fn eval_all(
        &mut self,
        mut operands: Vec<Operand>,
        args: &[HirExpr],
    ) -> Option<Vec<Operand>> {
        for (i, arg) in args.iter().enumerate() {
            operands.push(self.eval_before(arg, &args[i + 1..])?);
        }
        Some(operands)
    }

    /// [`Self::eval_all`] with the omitted arguments of a call to `wk`.
    pub(super) fn eval_call(
        &mut self,
        wk: WellKnown,
        receiver: Vec<Operand>,
        args: &[HirExpr],
    ) -> Option<Vec<Operand>> {
        let receivers = receiver.len();
        let mut operands = self.eval_all(receiver, args)?;
        if takes_duration(wk) {
            for (operand, arg) in operands[receivers..].iter_mut().zip(args) {
                *operand = self.milliseconds(operand.clone(), arg);
            }
        }
        if let Some((parameters, callbacks, value)) = defaults(wk) {
            let missing = parameters.saturating_sub(args.len());
            let at = operands.len().saturating_sub(callbacks);
            let value = std::iter::repeat_n(Operand::const_i64(value), missing);
            operands.splice(at..at, value);
        }
        Some(operands)
    }

    /// The runtime counts time in milliseconds, the only field of a `Duration`.
    /// Other values stay as they are.
    pub(super) fn milliseconds(&mut self, value: Operand, arg: &HirExpr) -> Operand {
        let ty = self.resolve_ty(&arg.ty);
        if ty.nominal_def() != Some(WellKnown::Duration.def_id()) {
            return value;
        }
        let ty = self.lower_ty(&ty);
        let duration = self.b.save(value, ty, arg.span);
        Operand::Copy(Place::local(duration).field(0))
    }

    /// Call a runtime function and return its result.
    pub(super) fn call_runtime(
        &mut self,
        symbol: &str,
        operands: Vec<Operand>,
        result: &Ty,
        span: Span,
    ) -> Operand {
        let ty = self.lower_ty(result);
        let out = self.result_slot(ty, None, span);
        let cancels =
            lookup_runtime_symbol(symbol).is_some_and(|symbol| symbol.parks && !symbol.refuses);
        let cancel = |this: &mut Self, span| cancels.then(|| this.cancel_edge(span)).flatten();
        self.call_into(MirCallee::runtime(symbol), operands, out, cancel, span)
    }
}
