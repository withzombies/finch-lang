//! Use the same document constructor as the parser. Scalar checks consume
//! a published root. Collection reads borrow a stack-owned root so the
//! solver can check the arena without another box or publication step.
use crate::codec::tree::{Field, Span, Visited, visit_field};
use crate::codec::{
    CodecNode, RtCodecHandle, Tree, rt_codec_dec_boolean, rt_codec_dec_float, rt_codec_dec_free,
    rt_codec_dec_list, rt_codec_dec_list_elem, rt_codec_dec_list_len, rt_codec_dec_map_key,
    rt_codec_dec_map_len, rt_codec_dec_map_val, rt_codec_dec_record, rt_codec_dec_string,
    rt_codec_list_next, take_next,
};
use core::ptr::null_mut;
use finch_abi::EMPTY_BUFFER_HANDLE;

// These replacements only reject impossible paths. A mistakenly reached
// allocation or error is a counterexample, never a simulated success.
#[cfg(kani)]
fn unexpected_record(
    _: &mut crate::codec::DecoderArena,
    _: &std::sync::Arc<crate::codec::CodecDoc>,
    _: usize,
) -> *mut RtCodecHandle {
    panic!("a null node cannot open a record")
}

#[cfg(kani)]
fn unexpected_value(
    _: &mut crate::codec::DecoderArena,
    _: &std::sync::Arc<crate::codec::CodecDoc>,
    _: usize,
) -> *mut RtCodecHandle {
    panic!("a missing entry cannot allocate an arena handle")
}

#[cfg(kani)]
// SAFETY: Match the raw error writer's signature without touching the slot.
unsafe fn unexpected_error(_: *mut *mut finch_abi::BufferHeader, _: &str) {
    panic!("a valid object cannot report a record error")
}

fn tree(node: CodecNode) -> Tree {
    Tree {
        nodes: vec![node],
        ..Tree::default()
    }
}

fn boolean(accepted: bool, flag: bool) {
    let node = if accepted {
        CodecNode::Bool(flag)
    } else {
        CodecNode::Null
    };
    let root = RtCodecHandle::parsed_fixture(tree(node), 0);
    let mut byte = 7_u8;
    // SAFETY: The root is live and the result is a local byte.
    let status = unsafe {
        let status = rt_codec_dec_boolean(root, (&raw mut byte).cast(), null_mut());
        rt_codec_dec_free(root);
        status
    };
    assert!(
        if accepted {
            status == -1 && byte == if flag { 1 } else { 0 }
        } else {
            status == 3 && byte == 7
        },
        "only a Boolean overwrites the result with its ABI byte"
    );
    #[cfg(kani)]
    {
        kani::cover!(accepted && byte == 1, "true is one");
        kani::cover!(accepted && byte == 0, "false is zero");
        kani::cover!(
            !accepted && byte == 7,
            "a null value leaves the byte intact"
        );
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::string::string_from_str, super::no_string)
)]
fn proof_codec_boolean_output() {
    #[cfg(kani)]
    boolean(kani::any(), kani::any());
    #[cfg(not(kani))]
    {
        boolean(true, true);
        boolean(true, false);
        boolean(false, false);
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::string::string_from_str, super::no_string)
)]
#[cfg_attr(kani, kani::stub(crate::codec::DecoderArena::open, unexpected_record))]
fn proof_codec_non_record() {
    let mut root = RtCodecHandle::root(tree(CodecNode::Null), 0);
    let marker = core::ptr::dangling_mut();
    let mut record = marker;
    // SAFETY: The non-object root is live during the read. The sentinel in
    // the writable slot is compared only and is never dereferenced.
    unsafe {
        let status = rt_codec_dec_record(
            &raw mut root,
            EMPTY_BUFFER_HANDLE,
            &raw mut record,
            null_mut(),
        );
        assert!(
            status == 3 && record == marker,
            "a scalar never opens a record"
        );
        #[cfg(kani)]
        kani::cover!(status == 3 && record == marker, "rejected an explicit null");
    }
}

fn float(integral: bool, accepted: bool) {
    // Halfway between two representable doubles, rounded to even.
    let node = if !accepted {
        CodecNode::Null
    } else if integral {
        CodecNode::Int(9_007_199_254_740_993)
    } else {
        CodecNode::Float(-0.0)
    };
    let root = RtCodecHandle::parsed_fixture(tree(node), 0);
    let mut value = 3.5;
    // SAFETY: The single read precedes root teardown and writes a local f64.
    let status = unsafe {
        let status = rt_codec_dec_float(root, &raw mut value, null_mut());
        rt_codec_dec_free(root);
        status
    };
    assert!(
        if !accepted {
            status == 3 && value == 3.5
        } else if integral {
            status == -1 && value == 9_007_199_254_740_992.0
        } else {
            status == -1 && value.to_bits() == 1 << 63
        },
        "Float64 preserves signed zero, rounds integers and refuses null"
    );
    #[cfg(kani)]
    {
        kani::cover!(
            accepted && !integral && value.is_sign_negative(),
            "negative zero"
        );
        kani::cover!(accepted && integral && value > 3.5, "rounded integer");
        kani::cover!(!accepted && value == 3.5, "no write for null");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::string::string_from_str, super::no_string)
)]
fn proof_codec_float_output() {
    #[cfg(kani)]
    float(kani::any(), kani::any());
    #[cfg(not(kani))]
    {
        float(true, true);
        float(false, true);
        float(false, false);
    }
}

fn string(accepted: bool) {
    let node = if accepted {
        CodecNode::Str(Span { start: 0, len: 3 })
    } else {
        CodecNode::Null
    };
    let document = Tree {
        text: "é\0".to_owned(),
        ..tree(node)
    };
    let root = RtCodecHandle::parsed_fixture(document, 0);
    let mut text = EMPTY_BUFFER_HANDLE;
    let mut message = EMPTY_BUFFER_HANDLE;
    // SAFETY: Both output slots are exclusive. Only the selected string is
    // owned by this caller and its bytes must outlive the entire document.
    unsafe {
        let status = rt_codec_dec_string(root, &raw mut text, &raw mut message);
        rt_codec_dec_free(root);
        assert!(
            if accepted {
                status == -1 && !text.is_null() && message.is_null()
            } else {
                status == 3 && text.is_null() && !message.is_null()
            },
            "the decoder must transfer one string to the selected slot"
        );
        #[cfg(kani)]
        {
            kani::cover!(
                accepted && !text.is_null(),
                "owned string after root release"
            );
            kani::cover!(
                !accepted && !message.is_null(),
                "owned diagnostic after root release"
            );
        }
        if accepted {
            super::check_text(text, "é\0");
        } else {
            super::check_text(message, "String");
        }
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
fn proof_codec_string_output() {
    #[cfg(kani)]
    string(kani::any());
    #[cfg(not(kani))]
    {
        string(true);
        string(false);
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::string::string_from_str, super::no_string)
)]
fn proof_codec_list_output() {
    let mut owner = RtCodecHandle::root(tree(CodecNode::Array(Span::default())), 0);
    let mut len = -1;
    // SAFETY: The live root is borrowed once and writes one local word.
    let status = unsafe { rt_codec_dec_list_len(&raw mut owner, &raw mut len, null_mut()) };
    assert!(
        status == -1 && len == 0,
        "an empty array overwrites the length with zero"
    );
    #[cfg(kani)]
    kani::cover!(status == -1 && len == 0, "empty array");
}

// Successful publication is checked in proof_codec_borrowed_values and
// the native arena growth tests. No index can be valid for an empty list.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(kani, kani::stub(crate::codec::DecoderArena::value, unexpected_value))]
fn proof_codec_list_child() {
    let mut owner = RtCodecHandle::root(tree(CodecNode::Array(Span::default())), 0);
    #[cfg(kani)]
    let index = kani::any();
    #[cfg(not(kani))]
    let index = 0;
    // SAFETY: The real empty list is live throughout this lookup.
    let child = unsafe { rt_codec_dec_list_elem(&raw mut owner, index) };
    assert!(child.is_null(), "an empty list must not publish a child");
    #[cfg(kani)]
    kani::cover!(
        index == 0 && child.is_null(),
        "first index is already past the end"
    );
}

#[cfg(kani)]
fn lent_list(
    _: &mut crate::codec::DecoderArena,
    _: &std::sync::Arc<crate::codec::CodecDoc>,
    node: usize,
) -> *mut RtCodecHandle {
    assert!(node == 0, "the list belongs to the selected node");
    std::ptr::dangling_mut()
}

/// The opener is replaced, so the arena stays empty. The native and Miri test
/// `an_opened_list_keeps_its_own_position` checks real handles and growth.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(kani, kani::stub(crate::codec::DecoderArena::open_list, lent_list))]
#[cfg_attr(kani, kani::stub(crate::codec::DecoderArena::value, unexpected_value))]
#[cfg_attr(kani, kani::stub(crate::codec::write_err_msg, unexpected_error))]
fn proof_codec_opened_list() {
    let mut owner = RtCodecHandle::root(tree(CodecNode::Array(Span::default())), 0);
    let root = &raw mut owner;
    let mut list = null_mut();
    // SAFETY: The root is live for each call. The published pointer is only
    // compared.
    let (absent, unopened, status) = unsafe {
        (
            rt_codec_list_next(null_mut()),
            rt_codec_list_next(root),
            rt_codec_dec_list(root, &raw mut list, null_mut()),
        )
    };
    assert!(
        absent.is_null() && unopened.is_null(),
        "only an opened list has items"
    );
    assert!(
        status == -1 && !list.is_null() && list != root,
        "an array publishes the list that was opened"
    );
    #[cfg(kani)]
    kani::cover!(status == -1 && !list.is_null(), "published list");
}

fn position(start: usize) {
    let items = [7, 9];
    let mut taken = start;
    let item = take_next(&items, &mut taken);
    let (expected, after) = match start {
        0 => (Some(7), 1),
        1 => (Some(9), 2),
        _ => (None, start),
    };
    assert!(
        item == expected && taken == after,
        "each item is taken once and in order"
    );
    #[cfg(kani)]
    {
        kani::cover!(item == Some(9), "last item");
        kani::cover!(start == 2 && item.is_none(), "end of the list");
        kani::cover!(
            start == usize::MAX && item.is_none(),
            "no position overflows"
        );
    }
}

#[cfg_attr(kani, kani::proof)]
fn proof_codec_list_position() {
    #[cfg(kani)]
    position(kani::any());
    #[cfg(not(kani))]
    for start in [0, 1, 2, usize::MAX] {
        position(start);
    }
}

fn empty_object() -> RtCodecHandle {
    RtCodecHandle::root(tree(CodecNode::Object(Span::default())), 0)
}

fn object_with_key(key: &str) -> RtCodecHandle {
    let all = Span {
        start: 0,
        len: key.len(),
    };
    let object = CodecNode::Object(Span { start: 0, len: 1 });
    let document = Tree {
        nodes: vec![CodecNode::Null, object],
        fields: vec![Field { key: all, value: 0 }],
        text: key.to_owned(),
        ..Tree::default()
    };
    RtCodecHandle::root(document, 1)
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::string::string_from_str, super::no_string)
)]
fn proof_codec_map_output() {
    let mut owner = empty_object();
    let mut len = -1;
    // SAFETY: The live root is borrowed once and writes one local word.
    let status = unsafe { rt_codec_dec_map_len(&raw mut owner, &raw mut len, null_mut()) };
    assert!(
        status == -1 && len == 0,
        "an empty map overwrites the length with zero"
    );
    #[cfg(kani)]
    kani::cover!(status == -1 && len == 0, "empty object");
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
fn proof_codec_map_key() {
    let mut owner = object_with_key("x");
    // SAFETY: The map is live during the read. Its returned key is owned
    // and must be usable after the entire document has been released.
    unsafe {
        let key = rt_codec_dec_map_key(&raw mut owner, 0);
        drop(owner);
        #[cfg(kani)]
        kani::cover!(!key.is_null(), "map key survives root teardown");
        super::check_text(key, "x");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(kani, kani::stub(crate::codec::DecoderArena::value, unexpected_value))]
fn proof_codec_map_child() {
    let mut owner = empty_object();
    #[cfg(kani)]
    let index = kani::any();
    #[cfg(not(kani))]
    let index = 0;
    // SAFETY: The real empty map is live throughout this lookup.
    let child = unsafe { rt_codec_dec_map_val(&raw mut owner, index) };
    assert!(child.is_null(), "an empty map must not publish a child");
    #[cfg(kani)]
    kani::cover!(
        index == 0 && child.is_null(),
        "empty map has no first value"
    );
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::string::string_from_str, super::no_string)
)]
#[cfg_attr(kani, kani::stub(crate::codec::write_err_msg, unexpected_error))]
fn proof_codec_record_output() {
    // Keep a small, stack-owned payload behind the real selected pointer.
    // Full arena retention is checked by the native and Miri growth tests.
    let mut payload = 17u8;
    let borrowed = &raw mut payload;
    let mut record = null_mut();
    // SAFETY: The output is a local slot, and the opener lends a
    // pointer that remains live throughout the check.
    let status = unsafe {
        crate::codec::publish_opened(true, "User", &raw mut record, null_mut(), || borrowed)
    };
    assert!(
        status == -1 && record == borrowed,
        "a valid object publishes the exact borrowed record address"
    );
    #[cfg(kani)]
    kani::cover!(
        status == -1 && record == borrowed,
        "selected record pointer"
    );
}

// The native parser test checks the first unvisited key under a poisoned
// lock. Here the production publisher must transfer an independent string
// for a selected name and preserve the slot when there is no unknown key.
fn unknown_field(unread: bool) {
    let source = "x".to_owned();
    let mut key = EMPTY_BUFFER_HANDLE;
    let mut ptr = &raw mut key;
    // SAFETY: The optional output is one local, writable string slot.
    let slot = unsafe { crate::ffi::output_slot(&mut ptr) };
    let status = crate::codec::report_unknown(unread.then_some(source.as_str()), slot);
    drop(source);
    assert!(
        if unread {
            status == 1 && !key.is_null()
        } else {
            status == -1 && key.is_null()
        },
        "only an unread field publishes an owned name"
    );
    #[cfg(kani)]
    {
        kani::cover!(status == 1 && !key.is_null(), "unvisited field");
        kani::cover!(status == -1 && key.is_null(), "all fields visited");
    }
    if unread {
        // SAFETY: The sole owned diagnostic survives the source string.
        unsafe { super::check_text(key, "x") };
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
fn proof_codec_unknown_field() {
    #[cfg(kani)]
    unknown_field(kani::any());
    #[cfg(not(kani))]
    {
        unknown_field(true);
        unknown_field(false);
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
fn proof_codec_missing_field() {
    let mut visited = Visited::default();
    let child = visit_field("", &[], &mut visited, "");
    assert!(
        child.is_none() && visited.count() == 0,
        "an absent field must not select or mark a node"
    );
    #[cfg(kani)]
    kani::cover!(
        child.is_none() && visited.count() == 0,
        "an empty record has no fields"
    );
}

/// Two fields with empty and unequal keys, looked up in either order. The first
/// lookup moves the place where the second one starts.
fn field_visit(second_first: bool) {
    let one = Span { start: 0, len: 1 };
    let fields = [
        Field {
            key: Span::default(),
            value: 17,
        },
        Field {
            key: one,
            value: 18,
        },
    ];
    let mut visited = Visited::default();
    let order = if second_first { ["x", ""] } else { ["", "x"] };
    let nodes = order.map(|key| visit_field("x", &fields, &mut visited, key));
    let expected = if second_first {
        [Some(18), Some(17)]
    } else {
        [Some(17), Some(18)]
    };
    assert!(
        nodes == expected && visited.count() == 2 && visited.contains(0) && visited.contains(1),
        "a field lookup records its node in the visit set"
    );
    let again = visit_field("x", &fields, &mut visited, order[0]);
    assert!(
        again == expected[0] && visited.count() == 2,
        "a field counts once"
    );
    #[cfg(kani)]
    {
        kani::cover!(second_first, "the search starts again at the front");
        kani::cover!(!second_first, "the search goes on behind the last field");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
fn proof_codec_field_visit() {
    // Each order has known keys, so the prover follows one search at a time.
    #[cfg(kani)]
    if kani::any() {
        field_visit(true);
    } else {
        field_visit(false);
    }
    #[cfg(not(kani))]
    {
        field_visit(true);
        field_visit(false);
    }
}

#[cfg(not(kani))]
pub(super) fn smoke() {
    proof_codec_boolean_output();
    proof_codec_non_record();
    proof_codec_float_output();
    proof_codec_string_output();
    proof_codec_list_output();
    proof_codec_list_child();
    proof_codec_opened_list();
    proof_codec_list_position();
    proof_codec_map_output();
    proof_codec_map_key();
    proof_codec_map_child();
    proof_codec_record_output();
    proof_codec_unknown_field();
    proof_codec_field_visit();
    proof_codec_missing_field();
}
