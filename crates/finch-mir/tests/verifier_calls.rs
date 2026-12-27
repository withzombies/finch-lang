//! A call of the runtime or of a builtin has to agree with the signature of
//! the function. Each of these calls would otherwise compile and hand over a
//! word of another meaning.
#![allow(clippy::expect_used)]

use finch_abi::builtins::BuiltinId;
use finch_abi::symbols::*;
use finch_diagnostics::{FileId, Span};
use finch_mir::{
    ClassId, EnumShape, EnumVariantDef, FuncId, LocalId, MirBuilder, MirCallee, MirModule, MirType,
    Operand, Place, TraitId, VerifyErrorKind, verify_function,
};

const HERE: Span = Span::from_offsets(FileId::new(0), 3, 9);

fn bytes() -> MirType {
    MirType::array(MirType::u8())
}

fn object() -> MirType {
    MirType::Class(ClassId::new(0))
}

/// What the verifier says about one call with arguments of these types.
fn refusal(
    module: &MirModule,
    callee: MirCallee,
    args: &[MirType],
    dest: Option<MirType>,
) -> Option<String> {
    let params = args.iter().map(|ty| (None, ty.clone(), HERE)).collect();
    let mut b = MirBuilder::new_function(FuncId::new(0), "call", params, MirType::Void, HERE);
    let args = (1..=args.len() as u32)
        .map(|arg| Operand::move_local(LocalId::new(arg)))
        .collect();
    let dest = dest.map(|ty| Place::local(b.new_temp(ty, None, HERE)));
    let next = b.new_block();
    b.call(callee, args, dest, next, None, None, false, HERE);
    b.switch_to_block(next);
    b.trap(finch_mir::TrapReason::Unreachable, HERE);
    let errors = match verify_function(module, &b.finish()) {
        Ok(()) => return None,
        Err(errors) => errors,
    };
    let error = errors.first().expect("a refusal has an error");
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!((error.function.as_str(), error.span), ("call", HERE));
    assert!(
        matches!(error.kind, VerifyErrorKind::InvalidStructure(_)),
        "{error:?}"
    );
    Some(error.message.clone())
}

fn assert_refused(callee: MirCallee, args: &[MirType], dest: Option<MirType>, why: &str) {
    let found = refusal(&MirModule::default(), callee, args, dest);
    assert_eq!(found.as_deref(), Some(why));
}

fn assert_accepted(callee: MirCallee, args: &[MirType], dest: Option<MirType>) {
    let found = refusal(&MirModule::default(), callee, args, dest);
    assert_eq!(found, None);
}

#[test]
fn a_runtime_call_has_the_kinds_of_its_row() {
    use MirType::{Bool, RawPtr, String as Text, Void};
    let int = MirType::i64;
    let call = MirCallee::runtime;

    assert_accepted(call(RT_STRING_CMP), &[Text, Text], Some(MirType::i32()));
    assert_accepted(call(RT_SCOPE_BEGIN), &[RawPtr], Some(RawPtr));
    assert_accepted(call(RT_SCOPE_CANCEL), &[RawPtr], None);
    assert_accepted(call(RT_ACTOR_ENTER), &[object()], None);

    for (symbol, args, dest, why) in [
        // An Int is no address, and an address is no Int.
        (
            RT_SCOPE_CANCEL,
            vec![int()],
            None,
            "argument 0 is a Pointer, not `Int`",
        ),
        (
            RT_ALLOC_RAW,
            vec![RawPtr],
            Some(RawPtr),
            "argument 0 is a I64, not `RawPtr`",
        ),
        // A plain address has no count, and an object is no plain address.
        (
            RT_ACTOR_ENTER,
            vec![RawPtr],
            None,
            "argument 0 is a Object, not `RawPtr`",
        ),
        (
            RT_SCOPE_CANCEL,
            vec![object()],
            None,
            "argument 0 is a Pointer, not `class#0`",
        ),
        // An object is more than a buffer.
        (
            RT_STRING_CMP,
            vec![Text, object()],
            Some(MirType::i32()),
            "argument 1 is a Buffer, not `class#0`",
        ),
        // One too few, and one too many.
        (
            RT_STRING_CMP,
            vec![Text],
            Some(MirType::i32()),
            "the function takes more arguments, found 1",
        ),
        (
            RT_SCOPE_CANCEL,
            vec![RawPtr, RawPtr],
            None,
            "the function takes fewer arguments, found 2",
        ),
        // The wrong result, a wrong width and a byte for a Bool.
        (
            RT_STRING_CMP,
            vec![Text, Text],
            Some(int()),
            "it returns a I32, not `Int`",
        ),
        (
            RT_SCOPE_BEGIN,
            vec![RawPtr],
            Some(int()),
            "it returns a Pointer, not `Int`",
        ),
        (
            RT_CANCEL_IS_REQUESTED,
            vec![RawPtr],
            Some(MirType::u8()),
            "it returns a Bool, not `UInt8`",
        ),
        (
            RT_SCOPE_CANCEL,
            vec![RawPtr],
            Some(Bool),
            "it returns nothing, not `Bool`",
        ),
        (
            RT_SCOPE_BEGIN,
            vec![RawPtr],
            Some(Void),
            "it returns a Pointer, not `Void`",
        ),
    ] {
        let why = format!("call of `{symbol}`: {why}");
        assert_refused(call(symbol), &args, dest, &why);
    }
    assert_refused(
        call("rt_no_such_function"),
        &[],
        None,
        "unknown runtime operation rt_no_such_function",
    );
}

/// The plan names what codegen adds: a slot for the element, a slot for the
/// message, the place of the call. Its slots have kinds too.
#[test]
fn a_planned_call_answers_for_what_codegen_adds() {
    let mut module = MirModule::new("planned");
    let mut result = |name: &str, ok: MirType| {
        let case = |tag, name: &str, ty| EnumVariantDef::new(tag, name, vec![ty]);
        let cases = vec![case(0, "ok", ok), case(1, "err", MirType::i64())];
        let id = module.add_enum(name, cases, true, false, false, HERE);
        module.enums[id.index()].shape = EnumShape::Result;
        MirType::Enum(id)
    };
    let (file, text) = (
        result("FileResult", object()),
        result("TextResult", MirType::RawPtr),
    );
    let open = |dest| {
        let callee = MirCallee::runtime(RT_FINCH_FILE_OPEN);
        refusal(&module, callee, &[MirType::String], Some(dest))
    };
    assert_eq!(open(file), None);
    assert_eq!(
        open(text).as_deref(),
        Some("call of `rt_finch_file_open`: the result is a Slot(Object), not `TextResult`")
    );
    assert_eq!(
        open(MirType::Bool).as_deref(),
        Some("call of `rt_finch_file_open`: the result is a Slot(Object), not `Bool`")
    );

    let ints = MirType::array(MirType::i64());
    let push = MirCallee::runtime(RT_ARRAY_PUSH);
    let args = [ints.clone(), MirType::i64()];
    assert_accepted(push.clone(), &args, Some(ints.clone()));
    assert_refused(
        push.clone(),
        &args[..1],
        Some(ints.clone()),
        "call of `rt_array_push`: argument 1 is missing",
    );
    assert_refused(
        push,
        &[ints.clone(), MirType::i64(), MirType::RawPtr],
        Some(ints),
        "call of `rt_array_push`: the function does not receive all 3 values",
    );
}

/// To the C function, text and an array are both buffers. The declaration of
/// a builtin says which one it is.
#[test]
fn a_builtin_takes_the_types_that_it_declares() {
    let cos = MirCallee::Builtin(BuiltinId::rt_math_cos);
    let float = || MirType::Float64;
    assert_accepted(cos.clone(), &[float()], Some(float()));
    assert_refused(
        cos.clone(),
        &[],
        Some(float()),
        "0 arguments for `rt_math_cos`, which takes 1",
    );
    assert_refused(
        cos.clone(),
        &[MirType::i64()],
        Some(float()),
        "argument 0 of `rt_math_cos` is a Float64, not `Int`",
    );
    assert_refused(
        cos,
        &[float()],
        Some(MirType::i64()),
        "`rt_math_cos` returns a Float64, not `Int`",
    );

    let escape = MirCallee::Builtin(BuiltinId::rt_term_escape);
    let text = || MirType::String;
    assert_accepted(escape.clone(), &[text()], Some(text()));
    assert_refused(
        escape.clone(),
        &[bytes()],
        Some(text()),
        "argument 0 of `rt_term_escape` is a Text, not `[UInt8]`",
    );
    assert_refused(
        escape,
        &[text()],
        Some(bytes()),
        "`rt_term_escape` returns a Text, not `[UInt8]`",
    );
}

fn stream(item: MirType) -> MirType {
    MirType::Stream(Box::new(item))
}

fn closure(params: &[MirType], ret: MirType) -> MirType {
    MirType::Closure {
        params: params.to_vec(),
        ret: Box::new(ret),
        is_send: true,
    }
}

/// The runtime makes room for what a closure takes and returns from the
/// tables of the call, so a closure of other types would write past it.
#[test]
fn a_callback_has_the_types_that_the_runtime_makes_room_for() {
    let int = MirType::i64;
    let text = || MirType::String;
    let map = MirCallee::runtime(RT_STREAM_MAP);
    let call = |f| [stream(int()), f];
    let texts = || Some(stream(text()));
    assert_accepted(map.clone(), &call(closure(&[int()], text())), texts());
    for (f, shown) in [
        (closure(&[int()], int()), "(Int) -> Int"),
        (closure(&[text()], text()), "(String) -> String"),
        (closure(&[], text()), "() -> String"),
        (closure(&[int(), int()], text()), "(Int, Int) -> String"),
    ] {
        let found = refusal(&MirModule::default(), map.clone(), &call(f), texts());
        let found = found.expect("the closure has other types");
        assert!(
            found.starts_with("call of `rt_stream_map`: the callback `") && found.contains(shown),
            "{found}"
        );
    }

    let keep = MirCallee::runtime(RT_STREAM_FILTER);
    let ints = || Some(stream(int()));
    let test = |ret| call(closure(&[int()], ret));
    assert_accepted(keep.clone(), &test(MirType::Bool), ints());
    assert!(refusal(&MirModule::default(), keep, &test(int()), ints()).is_some());
}

/// The runtime passes a value on without boxing it again. So a callback can
/// ignore a trait of what it takes and promise more for what it returns. The
/// other way round it would call a method that the box does not have, or a
/// private object would reach another task.
#[test]
fn a_callback_asks_for_no_more_and_promises_no_less() {
    let boxed = |traits: &[u32], is_send| MirType::Existential {
        traits: traits.iter().map(|id| TraitId::new(*id)).collect(),
        is_send,
    };
    let call = |is_send| {
        let mut call = closure(&[], MirType::Void);
        if let MirType::Closure { is_send: mark, .. } = &mut call {
            *mark = is_send;
        }
        call
    };
    for (more, less) in [
        (boxed(&[1, 2], false), boxed(&[1], false)),
        (boxed(&[1], true), boxed(&[1], false)),
        (call(true), call(false)),
    ] {
        let map = |item: &MirType, takes: &MirType, gives: &MirType, out: &MirType| {
            let f = closure(std::slice::from_ref(takes), gives.clone());
            let args = [stream(item.clone()), f];
            let callee = MirCallee::runtime(RT_STREAM_MAP);
            refusal(
                &MirModule::default(),
                callee,
                &args,
                Some(stream(out.clone())),
            )
        };
        assert_eq!(map(&more, &less, &more, &less), None);
        for found in [
            map(&less, &more, &more, &less),
            map(&more, &less, &less, &more),
        ] {
            let found = found.expect("the callback asks for more or promises less");
            assert!(found.contains("the callback `"), "{found}");
        }
    }
}

/// An array and a stream are both objects with items. The runtime reads the
/// source of a stream as a handle and would find none in an array.
#[test]
fn a_stream_operation_takes_a_stream() {
    let ints = || MirType::array(MirType::i64());
    let latest = MirCallee::runtime(RT_STREAM_LATEST);
    let out = || Some(stream(MirType::i64()));
    assert_accepted(latest.clone(), &[stream(MirType::i64())], out());
    assert_refused(
        latest,
        &[ints()],
        out(),
        "call of `rt_stream_latest`: argument 0 is a Object, not `[Int]`",
    );
}
