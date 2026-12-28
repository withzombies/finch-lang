//! Reuse the original ABI pointers after growing and revisiting the arena.
//! The test never dereferences a raw pointer after root teardown.
use super::*;
use crate::arc::rt_rc_dec;
use core::ptr::null_mut;

#[test]
fn borrowed_children_survive_growth_aliases_and_root_cleanup() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<RtCodecHandle>();
    assert_send_sync::<CodecDoc>();

    let input = alloc_finch_str(r#"{"nested":{"id":17},"other":17}"#);
    let key = alloc_finch_str("nested");
    let other = alloc_finch_str("other");
    let id = alloc_finch_str("id");
    let mut root = null_mut();

    // SAFETY: All returned decoders are borrowed until the single
    // final root free. Inputs and output slots outlive every ABI call.
    unsafe {
        let status = rt_codec_parse_json(input, CODEC_MAX_DEPTH, &raw mut root, null_mut());
        assert_eq!(status, PARSE_OK);
        assert!(!root.is_null());
        rt_rc_dec(input.cast());

        let mut record = null_mut();
        assert_eq!(
            rt_codec_dec_record(root, EMPTY_BUFFER_HANDLE, &raw mut record, null_mut()),
            DEC_OK
        );
        let keys = rt_codec_rec_keys(record);
        assert_eq!(crate::collections::array::rt_array_len(keys), 2);
        rt_rc_dec(keys.cast());
        // Asking for the keys reads none of them.
        assert_eq!(
            rt_codec_dec_check_unknown(root, null_mut()),
            DEC_ERR_UNKNOWN_KEY
        );
        let early = rt_codec_rec_field_decoder(record, key);
        assert!(!early.is_null());
        let value = rt_codec_dec_map_val(early, 0);
        assert!(!value.is_null());
        let duplicate = rt_codec_rec_field_decoder(record, other);
        assert!(!duplicate.is_null() && duplicate != value);
        assert_eq!(rt_codec_dec_map_val(root, 0), early);
        assert_eq!(rt_codec_dec_check_unknown(root, null_mut()), DEC_OK);

        let doc = (*root).doc.get().unwrap();
        let root_observer = Arc::downgrade(&doc);
        let (initial, record_observer, value_observer) = doc.with_arena(|arena| {
            (
                arena.opened_records.capacity(),
                Arc::downgrade(&arena.opened_records[0]._handle),
                Arc::downgrade(arena.values[(*value).index / NEIGHBORS].as_ref().unwrap()),
            )
        });
        // A second view of one node must start with no visited keys.
        // Preserve all earlier record pointers across several reallocations.
        let mut history = Vec::new();
        for _ in 0..(initial * 4 + 1) {
            let mut next = null_mut();
            assert_eq!(
                rt_codec_dec_record(early, EMPTY_BUFFER_HANDLE, &raw mut next, null_mut()),
                DEC_OK
            );
            assert!(!next.is_null());
            assert_ne!(next, record);
            assert!(!history.contains(&next));
            history.push(next);
        }
        assert!(doc.with_arena(|arena| arena.opened_records.capacity() > initial));
        assert_eq!(
            rt_codec_dec_check_unknown(root, null_mut()),
            DEC_ERR_UNKNOWN_KEY
        );
        for next in history {
            assert_eq!(
                rt_codec_dec_check_unknown(root, null_mut()),
                DEC_ERR_UNKNOWN_KEY
            );
            assert_eq!(rt_codec_rec_field_decoder(next, id), value);
            assert_eq!(rt_codec_rec_field_decoder(next, id), value);
        }
        assert_eq!(rt_codec_dec_check_unknown(root, null_mut()), DEC_OK);
        assert_eq!(rt_codec_rec_field_decoder(record, key), early);
        let mut read = 0;
        assert_eq!(
            rt_codec_dec_integer(value, &raw mut read, null_mut()),
            DEC_OK
        );
        assert_eq!(read, 17);
        assert_eq!(
            doc.with_arena(|arena| arena.values.iter().flatten().count()),
            1
        );
        drop(doc);
        rt_codec_dec_free(root);
        assert!(root_observer.upgrade().is_none());
        assert!(record_observer.upgrade().is_none());
        assert!(value_observer.upgrade().is_none());
        for name in [key, other, id] {
            rt_rc_dec(name.cast());
        }
    }
}

#[test]
fn list_aliases_survive_first_last_and_invalid_index_lookups() {
    let source = alloc_finch_str("[[0,1,2,3,4,5,6,7,8,9],null,null]");
    let mut root = null_mut();
    // SAFETY: All child uses precede root teardown. The input has a
    // separate owner and can be released immediately after parsing.
    unsafe {
        assert_eq!(
            rt_codec_parse_json(source, CODEC_MAX_DEPTH, &raw mut root, null_mut()),
            PARSE_OK
        );
        rt_rc_dec(source.cast());
        let inner = rt_codec_dec_list_elem(root, 0);
        let first = rt_codec_dec_list_elem(inner, 0);
        for i in 0..10 {
            let child = rt_codec_dec_list_elem(inner, i);
            let mut value = -1;
            assert_eq!(
                rt_codec_dec_integer(child, &raw mut value, null_mut()),
                DEC_OK
            );
            assert_eq!(value, i);
        }
        for miss in [-1, i64::MIN, 10, i64::MAX] {
            assert!(rt_codec_dec_list_elem(inner, miss).is_null());
        }
        let a = rt_codec_dec_list_elem(root, 1);
        let b = rt_codec_dec_list_elem(root, 2);
        assert!(!a.is_null() && !b.is_null() && a != b);
        assert!(rt_codec_dec_is_null(a));
        assert!(rt_codec_dec_is_null(b));
        assert_eq!(rt_codec_dec_list_elem(root, 0), inner);
        assert_eq!(rt_codec_dec_list_elem(inner, 0), first);
        let mut value = -1;
        assert_eq!(
            rt_codec_dec_integer(first, &raw mut value, null_mut()),
            DEC_OK
        );
        assert_eq!(value, 0);
        rt_codec_dec_free(root);
    }
}

#[test]
fn concurrent_lookups_borrow_the_same_live_child() {
    let input = alloc_finch_str("[5]");
    let mut root = null_mut();
    // SAFETY: Shared references originate from a live root. Workers only
    // read opaque handles. The scope joins both workers before teardown.
    unsafe {
        assert_eq!(
            rt_codec_parse_json(input, CODEC_MAX_DEPTH, &raw mut root, null_mut()),
            PARSE_OK
        );
        rt_rc_dec(input.cast());
        let list = &*root;
        std::thread::scope(|scope| {
            let lookup = || {
                let child = rt_codec_dec_list_elem(std::ptr::from_ref(list).cast_mut(), 0);
                assert!(!child.is_null());
                let mut value = -1;
                assert_eq!(
                    rt_codec_dec_integer(child, &raw mut value, null_mut()),
                    DEC_OK
                );
                assert_eq!(value, 5);
                &*child
            };
            let first = scope.spawn(lookup);
            let second = scope.spawn(lookup);
            assert!(std::ptr::eq(first.join().unwrap(), second.join().unwrap()));
        });
        rt_codec_dec_free(root);
    }
}

#[test]
fn parse_commits_only_the_selected_slot_even_if_storage_overlaps() {
    let input = alloc_finch_str("17");
    let mut slot = MaybeUninit::<*mut RtCodecHandle>::uninit();
    let out = slot.as_mut_ptr();
    // SAFETY: Both pointers name one uninitialized, aligned pointer slot.
    // Only the result selected by the parse status is read and released.
    unsafe {
        assert_eq!(
            rt_codec_parse_json(input, CODEC_MAX_DEPTH, out, out.cast()),
            PARSE_OK
        );
        rt_rc_dec(input.cast());
        let root = out.read();
        let mut value = 0;
        assert_eq!(
            rt_codec_dec_integer(root, &raw mut value, null_mut()),
            DEC_OK
        );
        assert_eq!(value, 17);
        rt_codec_dec_free(root);
        assert_eq!(
            rt_codec_parse_json(EMPTY_BUFFER_HANDLE, CODEC_MAX_DEPTH, out, out.cast()),
            PARSE_ERR_SYNTAX
        );
        let err = out.cast::<*mut BufferHeader>().read();
        assert_eq!(
            crate::collections::string::string_as_str(err),
            "empty JSON input"
        );
        rt_rc_dec(err.cast());
    }
}

/// Two openings of one array each start at its first item. The handles stay
/// valid while the arena grows.
#[test]
fn an_opened_list_keeps_its_own_position() {
    let input = alloc_finch_str("[[5,6,7],true]");
    let mut root = null_mut();
    // SAFETY: Every handle is borrowed until the single final root free.
    unsafe {
        let status = rt_codec_parse_json(input, CODEC_MAX_DEPTH, &raw mut root, null_mut());
        assert_eq!(status, PARSE_OK);
        rt_rc_dec(input.cast());
        let open = |value| {
            let mut list = null_mut();
            assert_eq!(rt_codec_dec_list(value, &raw mut list, null_mut()), DEC_OK);
            list
        };
        let number = |value| {
            let mut n = 0;
            assert_eq!(rt_codec_dec_integer(value, &raw mut n, null_mut()), DEC_OK);
            n
        };
        let outer = open(root);
        let inner = rt_codec_list_next(outer);
        assert_eq!(inner, rt_codec_dec_list_elem(root, 0));
        let first = open(inner);
        assert_eq!(number(rt_codec_list_next(first)), 5);
        let second = open(inner);
        let more: Vec<_> = (0..100).map(|_| open(inner)).collect();
        assert_eq!(number(rt_codec_list_next(first)), 6);
        assert_eq!(number(rt_codec_list_next(second)), 5);
        assert_eq!(number(rt_codec_list_next(first)), 7);
        assert!(rt_codec_list_next(first).is_null());
        assert!(rt_codec_list_next(first).is_null());
        assert!(
            more.iter()
                .all(|&list| number(rt_codec_list_next(list)) == 5)
        );

        // A value that is no array opens nothing.
        let flag = rt_codec_list_next(outer);
        let mut list = null_mut();
        let mut message = null_mut();
        assert_eq!(
            rt_codec_dec_list(flag, &raw mut list, &raw mut message),
            DEC_ERR_INVALID_VALUE
        );
        assert!(list.is_null());
        assert_eq!(crate::collections::string::string_as_str(message), "Array");
        rt_rc_dec(message.cast());
        assert_eq!(rt_codec_dec_check_unknown(root, null_mut()), DEC_OK);
        rt_codec_dec_free(root);
    }
}
