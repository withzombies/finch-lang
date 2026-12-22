//! Test the actual allocation, CoW, publication and storage-only sweep paths.

use super::*;
use finch_rt::collections::dict::{rt_dict_keys_array, rt_dict_values_array};
use finch_rt::collections::set::rt_set_to_array;
use finch_rt::collections::{DictOps, SetOps};

extern "C" fn constant_hash(_: *const u8, _: u64, _: u64) -> u64 {
    0
}

// SAFETY: Both slots must hold initialized ARC handles.
unsafe extern "C" fn same_handle(a: *const u8, b: *const u8) -> bool {
    // SAFETY: Only installed for initialized, aligned ARC handle slots below.
    unsafe { a.cast::<*mut ObjHeader>().read() == b.cast::<*mut ObjHeader>().read() }
}

/// A buffer of at least 4096 bytes grows through a reallocation. Miri checks
/// the layout it passes for the old bytes, also with spare capacity.
#[test]
fn large_strings_and_arrays_keep_their_contents_when_they_grow() {
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();
    // SAFETY: Each edit consumes the only claim on its first operand. The
    // results are released below.
    unsafe {
        let mut expected = "é".repeat(2500);
        let mut text = string_from_str(&expected);
        for part in ["ab".repeat(1500), "z".repeat(9000)] {
            let more = string_from_str(&part);
            text = rt_string_concat(text, more);
            rt_rc_dec(more.cast());
            expected.push_str(&part);
            assert!((*text).cap >= expected.len());
            assert_eq!(string_as_str(text), expected);
        }
        rt_rc_dec(text.cast());

        let ops = array_elem_ops_copy::<i64>();
        let mut array = rt_array_new(600, &ops);
        for value in 0_i64..1300 {
            array = rt_array_push(array, (&raw const value).cast(), &ops);
        }
        assert_eq!((rt_array_len(array), (*array).cap), (1300, 2400));
        for index in 0..1300 {
            let mut value = -1_i64;
            rt_array_get(array, index, (&raw mut value).cast());
            assert_eq!(usize::try_from(value), Ok(index));
        }
        rt_rc_dec(array.cast());
    }
    assert_eq!(snap.delta_live(), 0);
}

#[derive(Clone, Copy, Debug)]
enum Edge {
    Slice,
    DictKey,
    DictValue,
    Set,
    Nested,
}

#[test]
fn private_buffers_preserve_live_aliases_then_collect_on_last_release() {
    let _guard = lock_telemetry();
    // SAFETY: Each collection receives matching slots and ops. Every mutation
    // consumes one claim. The collector owns the remaining two-way edges.
    unsafe {
        flush_suspects_current();
        for edge in [
            Edge::Slice,
            Edge::DictKey,
            Edge::DictValue,
            Edge::Set,
            Edge::Nested,
        ] {
            let snap = TelemetrySnapshot::capture();
            let node = rt_alloc_obj(&CYCLE_NODE_DESC);
            let handle = (&raw const node).cast::<u8>();
            let number = 1i64;
            let scalar = (&raw const number).cast::<u8>();
            let elem = array_elem_ops_rc();
            let buffer = match edge {
                Edge::Slice => {
                    let old = rt_array_push(EMPTY_BUFFER_HANDLE, handle, &elem);
                    rt_rc_inc(old.cast());
                    let copy = rt_array_set(old, 0, handle);
                    assert_ne!(copy, old);
                    let slice = rt_array_slice(copy, 0, 1);
                    rt_rc_dec(old.cast());
                    rt_rc_dec(copy.cast());
                    slice
                }
                Edge::DictKey | Edge::DictValue | Edge::Nested => {
                    let (ops, key, value) = if matches!(edge, Edge::DictKey) {
                        (
                            DictOps {
                                key: elem,
                                val: array_elem_ops_copy::<i64>(),
                                hash: constant_hash,
                                eq: same_handle,
                            },
                            handle,
                            scalar,
                        )
                    } else {
                        (dict_ops_i64_key(elem), scalar, handle)
                    };
                    let old = rt_dict_insert(EMPTY_BUFFER_HANDLE, key, value, &ops);
                    rt_rc_inc(old.cast());
                    let copy = rt_dict_insert(old, key, value, &ops);
                    assert_ne!(copy, old);
                    rt_rc_dec(old.cast());
                    let keys = rt_dict_keys_array(copy);
                    let values = rt_dict_values_array(copy);
                    assert_eq!(
                        (*keys).header.desc().flags.can_cycle(),
                        matches!(edge, Edge::DictKey)
                    );
                    assert_eq!(
                        (*values).header.desc().flags.can_cycle(),
                        !matches!(edge, Edge::DictKey)
                    );
                    rt_rc_dec(keys.cast());
                    rt_rc_dec(values.cast());
                    if matches!(edge, Edge::Nested) {
                        let outer =
                            rt_array_push(EMPTY_BUFFER_HANDLE, (&raw const copy).cast(), &elem);
                        rt_rc_dec(copy.cast());
                        outer
                    } else {
                        copy
                    }
                }
                Edge::Set => {
                    let ops = SetOps {
                        key: elem,
                        hash: constant_hash,
                        eq: same_handle,
                    };
                    let empty = core::ptr::null_mut::<ObjHeader>();
                    let old = rt_set_insert(EMPTY_BUFFER_HANDLE, (&raw const empty).cast(), &ops);
                    rt_rc_inc(old.cast());
                    let copy = rt_set_insert(old, handle, &ops);
                    assert_ne!(copy, old);
                    rt_rc_dec(old.cast());
                    let keys = rt_set_to_array(copy);
                    assert!((*keys).header.desc().flags.can_cycle());
                    rt_rc_dec(keys.cast());
                    copy
                }
            };
            let leaf = string_from_str("aliased leaf");
            rt_rc_inc(leaf.cast());
            rt_rc_inc(buffer.cast());
            node.cast::<u8>()
                .add(OBJ_HEADER_SIZE)
                .cast::<CycleNodePayload>()
                .write(CycleNodePayload {
                    edge1: buffer.cast(),
                    edge2: core::ptr::null_mut(),
                    aux: leaf.cast(),
                });
            rt_make_shared_leaves(buffer.cast());
            assert_eq!((*node).raw_count_word(Ordering::Acquire), 2, "{edge:?}");
            assert_eq!(
                (*buffer).header.raw_count_word(Ordering::Acquire),
                2,
                "{edge:?}"
            );
            assert_eq!((*leaf).header.raw_count_word(Ordering::Acquire), -2);
            rt_rc_dec_cyclic(node);
            assert_eq!(flush_suspects_current(), 0, "{edge:?}");
            rt_rc_dec_cyclic(buffer.cast());
            let expected = if matches!(edge, Edge::Nested) { 3 } else { 2 };
            assert_eq!(flush_suspects_current(), expected, "{edge:?}");
            assert_eq!((*leaf).header.raw_count_word(Ordering::Acquire), -1);
            rt_rc_dec(leaf.cast());
            assert_eq!(snap.delta_live(), 0, "{edge:?}");
        }
    }
}

#[test]
fn numeric_and_string_buffers_stay_shareable_and_acyclic() {
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();
    let scalar = array_elem_ops_copy::<i64>();
    // SAFETY: Each buffer has one original claim and one alias, released here.
    unsafe {
        for buffer in [
            rt_array_new(1, &scalar),
            rt_dict_new(1, &dict_ops_string_key(scalar)),
            rt_set_new(1, &set_ops_string()),
        ] {
            assert!(!(*buffer).header.desc().flags.can_cycle());
            rt_rc_inc(buffer.cast());
            rt_make_shared_leaves(buffer.cast());
            assert_eq!((*buffer).header.raw_count_word(Ordering::Acquire), -2);
            rt_rc_dec(buffer.cast());
            rt_rc_dec(buffer.cast());
        }
    }
    assert_eq!(snap.delta_live(), 0);
}
