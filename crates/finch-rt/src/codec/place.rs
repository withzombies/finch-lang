//! Where an error is in the input. Parsing and decoding only keep the index
//! of a node. The keys and positions around it are collected after a failure,
//! so input that decodes pays nothing for them.

use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE};

use super::{
    CodecNode, RtCodecHandle, Tree, alloc_finch_str, borrow_finch_string, decoder, parser,
    push_json_string,
};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step<'a> {
    Key(&'a str),
    Position(usize),
}

/// A container is always stored after its contents, so one pass from the
/// node to the end of the document meets every container around it.
pub(crate) fn steps(tree: &Tree, node: usize) -> Vec<Step<'_>> {
    let mut found = Vec::new();
    let mut inner = node;
    for (index, outer) in tree.nodes.iter().enumerate().skip(node.saturating_add(1)) {
        let step = match outer {
            CodecNode::Array(items) => items
                .of(&tree.items)
                .binary_search(&inner)
                .ok()
                .map(Step::Position),
            CodecNode::Object(fields) => fields
                .of(&tree.fields)
                .iter()
                .find(|field| field.value == inner)
                .map(|field| Step::Key(tree.text(field.key))),
            _ => None,
        };
        if let Some(step) = step {
            found.push(step);
            inner = index;
        }
    }
    found.reverse();
    found
}

/// The steps as a JSON array of keys and positions, such as `["birds",3]`.
/// `stdlib/json/json.finch` reads this text when a program asks for the path.
pub(super) fn text(steps: &[Step<'_>]) -> *mut BufferHeader {
    if steps.is_empty() {
        return EMPTY_BUFFER_HANDLE;
    }
    let mut out = String::new();
    for step in steps {
        out.push(if out.is_empty() { '[' } else { ',' });
        match step {
            Step::Key(key) => push_json_string(&mut out, key),
            Step::Position(at) => out.push_str(&at.to_string()),
        }
    }
    out.push(']');
    alloc_finch_str(&out)
}

/// `codec.ErrorPaths` in Finch counts from here for the readers that a program
/// writes itself. `FIRST_PLACE` in `stdlib/codec/error_paths.finch` is the same.
pub(crate) const OTHER_READERS: u32 = 1 << 31;

/// The place that an error keeps on its way out of a decoder: one more than
/// the index of the value at `dec`. An error that comes from further inside
/// already has its place in `known`. Zero means that there is none, and
/// numbers from [`OTHER_READERS`] on say nothing about this document.
///
/// # Safety
/// `dec` must be null or a live value decoder.
#[unsafe(no_mangle)]
// KANI: proof_codec_error_place
pub unsafe extern "C" fn rt_codec_dec_place(dec: *mut RtCodecHandle, known: u32) -> u32 {
    if (1..OTHER_READERS).contains(&known) {
        return known;
    }
    // SAFETY: The caller keeps this handle's root live for the read.
    // KANI: proof_codec_error_place
    let handle = unsafe { decoder(&dec) };
    // A document with more values than this fits in no memory.
    handle
        .and_then(|(_, node)| u32::try_from(node).ok()?.checked_add(1))
        .unwrap_or(0)
}

/// The path to a place that [`rt_codec_dec_place`] returned, for an error
/// that leaves the document. It is empty for the outermost value.
///
/// # Safety
/// `dec` must be null or a live decoder of the document.
#[unsafe(no_mangle)]
// KANI: proof_codec_error_place
pub unsafe extern "C" fn rt_codec_dec_path(
    dec: *mut RtCodecHandle,
    place: u32,
) -> *mut BufferHeader {
    // SAFETY: The caller keeps this handle's root live for the read.
    // KANI: proof_codec_error_place
    let handle = unsafe { decoder(&dec) };
    let (Some((doc, _)), Some(node)) = (handle, place.checked_sub(1)) else {
        return EMPTY_BUFFER_HANDLE;
    };
    text(&steps(&doc.tree, node as usize))
}

/// The path to the record with the key that `rt_codec_dec_check_unknown`
/// reports.
///
/// # Safety
/// `dec` must be null or a live decoder of the document.
#[unsafe(no_mangle)]
// KANI: proof_codec_error_place
pub unsafe extern "C" fn rt_codec_dec_unknown_path(dec: *mut RtCodecHandle) -> *mut BufferHeader {
    // SAFETY: The caller keeps this handle's root live for the read.
    // KANI: proof_codec_error_place
    let Some((doc, _)) = (unsafe { decoder(&dec) }) else {
        return EMPTY_BUFFER_HANDLE;
    };
    doc.unknown_key().map_or(EMPTY_BUFFER_HANDLE, |(node, _)| {
        text(&steps(&doc.tree, node))
    })
}

/// The path to the object that repeats a key. The parser stops there without
/// a document, so read the rejected text once more.
///
/// # Safety
/// `input` must be null or a valid Finch `String` handle.
#[unsafe(no_mangle)]
// KANI: proof_codec_error_place
pub unsafe extern "C" fn rt_codec_json_duplicate_path(
    input: *const BufferHeader,
) -> *mut BufferHeader {
    // SAFETY: The caller lends a live string for this call.
    // KANI: proof_codec_error_place
    let input = unsafe { borrow_finch_string(&input) };
    parser::duplicate_path(input)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn duplicate(input: &str) -> String {
        let path = parser::duplicate_path(input);
        // SAFETY: The parser returned one owned string, released here once.
        unsafe {
            let text = crate::collections::string::string_as_str(path).to_owned();
            crate::arc::rt_rc_dec(path.cast());
            text
        }
    }

    #[test]
    fn every_node_names_the_containers_around_it() {
        let input = r#"{"a":[7,{"b\"c":[8]}],"d":7}"#;
        let (tree, root) = parser::json(input, usize::MAX).unwrap();
        let shown: Vec<_> = (0..tree.nodes.len())
            .map(|node| steps(&tree, node))
            .collect();
        assert!(shown[root].is_empty());
        let at = |want: &[Step<'_>]| shown.iter().filter(|found| *found == want).count();
        use Step::{Key, Position};
        assert_eq!(at(&[Key("a"), Position(0)]), 1);
        assert_eq!(at(&[Key("a"), Position(1), Key("b\"c"), Position(0)]), 1);
        assert_eq!(at(&[Key("d")]), 1);
        assert!(steps(&tree, usize::MAX).is_empty());
    }

    #[test]
    fn a_repeated_key_names_its_object() {
        assert_eq!(duplicate(r#"{"a":1,"a":2}"#), "");
        assert_eq!(
            duplicate(r#"{"x":[0,{"y\n":{"a":1,"a":2}}]}"#),
            r#"["x",1,"y\n"]"#
        );
        assert_eq!(duplicate("[1"), "");
        assert_eq!(duplicate("[1]"), "");
    }
}
