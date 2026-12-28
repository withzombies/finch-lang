//! An error on its way out of a decoder keeps the place where it began.
use crate::codec::tree::Span;
use crate::codec::{CodecNode, RtCodecHandle, Tree, place};
use core::ptr::null_mut;
use finch_abi::EMPTY_BUFFER_HANDLE;

/// An error keeps the place that it already has. The outermost value has no
/// path, so no text is made for it. Native tests check longer paths.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::string::string_from_str, super::no_string)
)]
pub(super) fn proof_codec_error_place() {
    #[cfg(kani)]
    let known: u32 = kani::any();
    #[cfg(not(kani))]
    let known = 0;
    let tree = Tree {
        nodes: vec![CodecNode::Null, CodecNode::Array(Span { start: 0, len: 1 })],
        items: vec![0],
        ..Tree::default()
    };
    assert!(
        matches!(place::steps(&tree, 0)[..], [place::Step::Position(0)]),
        "an element is found at its position"
    );
    let mut owner = RtCodecHandle::root(tree, 1);
    let root = &raw mut owner;
    // SAFETY: The live root and the empty string are only read.
    unsafe {
        let placed = place::rt_codec_dec_place(root, known);
        let is_own = known != 0 && known < place::OTHER_READERS;
        assert!(
            placed == if is_own { known } else { 2 },
            "only an error without a place gets the one of this value"
        );
        let kept = if is_own { known } else { 0 };
        assert!(place::rt_codec_dec_place(null_mut(), known) == kept);
        assert!(place::rt_codec_dec_path(root, 2) == EMPTY_BUFFER_HANDLE);
        assert!(place::rt_codec_dec_path(null_mut(), known) == EMPTY_BUFFER_HANDLE);
        assert!(place::rt_codec_dec_unknown_path(root) == EMPTY_BUFFER_HANDLE);
        let path = place::rt_codec_json_duplicate_path(EMPTY_BUFFER_HANDLE);
        assert!(path == EMPTY_BUFFER_HANDLE);
        #[cfg(kani)]
        {
            kani::cover!(placed == 2 && known == 0, "a new error gets a place");
            kani::cover!(
                placed == 2 && known >= place::OTHER_READERS,
                "a number of another reader is no place here"
            );
            kani::cover!(placed == 7, "an error from further inside keeps its own");
        }
    }
}
