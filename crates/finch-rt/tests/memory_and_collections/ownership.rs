//! Test the actual allocation, CoW, publication and storage-only sweep paths.

use super::*;
use finch_abi::collections::ElementOwnership;
use finch_rt::arc::total_visits;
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

/// Joining two arrays makes one array of the right size. Repeated joins to an
/// array without another owner stay in place while there is room.
#[test]
fn a_whole_array_is_appended_with_one_allocation() {
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();
    let ops = array_elem_ops_copy::<i64>();
    let numbers = |from: i64, count: i64| {
        (from..from + count).fold(EMPTY_BUFFER_HANDLE, |array, value| {
            // SAFETY: The push consumes the only claim on the array.
            unsafe { rt_array_push(array, (&raw const value).cast(), &ops) }
        })
    };
    // SAFETY: Each append consumes a claim on its first operand. All other
    // claims are released below.
    unsafe {
        let (head, body) = (numbers(0, 4), numbers(4, 1000));
        rt_rc_inc(head.cast());
        let joined = rt_array_append_all(head, body);
        assert_eq!((rt_array_len(joined), (*joined).cap), (1004, 1004));
        assert_eq!((rt_array_len(head), rt_array_len(body)), (4, 1000));
        let mut grown = EMPTY_BUFFER_HANDLE;
        let mut moves = 0;
        for _ in 0..100 {
            let next = rt_array_append_all(grown, body);
            moves += usize::from(next != grown);
            grown = next;
        }
        assert!(moves <= 9, "{moves} buffers for 100 joins");
        assert_eq!(rt_array_len(grown), 100_000);
        for (array, index) in [(joined, 0), (joined, 3), (joined, 4), (joined, 1003)] {
            let mut value = -1_i64;
            rt_array_get(array, index, (&raw mut value).cast());
            assert_eq!(usize::try_from(value), Ok(index));
        }
        for array in [head, body, joined, grown] {
            rt_rc_dec(array.cast());
        }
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

/// How many edits a count covers, and the sizes that must not change it.
const EDITS: usize = if cfg!(miri) { 20 } else { 1000 };
const SIZES: [usize; 2] = if cfg!(miri) { [30, 90] } else { [1100, 5000] };

/// The visits that `EDITS` edits of a published collection cost, each
/// followed by another publication, as in a mutex.
fn visits_of_edits(size: usize, name: &str) -> usize {
    let ops = shared_ops();
    let table = dict_ops_string_key(ops);
    // An array that holds one string.
    let nested = |index: usize| {
        let text = string_from_str(&format!("item {index}"));
        // SAFETY: The array takes a claim of its own on the string.
        unsafe {
            let row = rt_array_push(EMPTY_BUFFER_HANDLE, (&raw const text).cast(), &ops);
            rt_rc_dec(text.cast());
            row
        }
    };
    let key = |index: usize| string_from_str(&format!("key {index}"));
    // SAFETY: Each edit consumes the only claim on the collection and takes
    // claims on its operands. Every claim made here is released here.
    unsafe {
        let edit = |old: *mut BufferHeader, index: usize, name: &str| {
            let (key, row) = (key(index), nested(index));
            let key_slot = (&raw const key).cast();
            let row_slot = (&raw const row).cast();
            let new = match name {
                "append" => rt_array_push(old, row_slot, &ops),
                "append all" => {
                    let rows = rt_array_push(EMPTY_BUFFER_HANDLE, row_slot, &ops);
                    let new = rt_array_append_all(old, rows);
                    rt_rc_dec(rows.cast());
                    new
                }
                "insert" => rt_array_insert(old, row_slot, &ops, 1),
                "set" => rt_array_set(old, index % size, row_slot),
                "remove" => rt_array_remove(old, 1),
                "pop" => {
                    let (mut array, mut last) = (old, EMPTY_BUFFER_HANDLE);
                    assert!(rt_array_pop(&raw mut array, (&raw mut last).cast()));
                    rt_rc_dec(last.cast());
                    array
                }
                "add entry" => rt_dict_insert(old, key_slot, row_slot, &table),
                "remove entry" => rt_dict_remove(old, key_slot),
                "add member" => rt_set_insert(old, key_slot, &set_ops_string()),
                _ => rt_set_remove(old, key_slot),
            };
            rt_rc_dec(key.cast());
            rt_rc_dec(row.cast());
            new
        };
        let grow = match name {
            "append" | "append all" | "insert" | "set" | "remove" | "pop" => "append",
            "add entry" | "remove entry" => "add entry",
            _ => "add member",
        };
        // An edit that adds starts behind the entries that are there. One
        // that removes takes the oldest ones and leaves some.
        let from = if name.starts_with("add") { size } else { 0 };
        let mut value = (0..size).fold(EMPTY_BUFFER_HANDLE, |old, i| edit(old, i, grow));
        rt_make_shared(value.cast());
        let before = total_visits();
        for index in from..from + EDITS {
            value = edit(value, index, name);
            let word = (*value).header.raw_count_word(Ordering::Acquire);
            assert_eq!(word, -1, "{name}: the edited collection stays shared");
            rt_make_shared(value.cast());
        }
        let visits = total_visits() - before;
        assert_no_private_child(value, name);
        rt_rc_dec(value.cast());
        visits
    }
}

/// Nothing private may be left behind a shared header.
///
/// # Safety
/// `value` must be a live collection.
unsafe fn assert_no_private_child(value: *mut BufferHeader, name: &str) {
    extern "C" fn collect(child: *mut ObjHeader, out: *mut u8) {
        // SAFETY: `out` is the vector below. The visit ends first.
        unsafe { (*out.cast::<Vec<*mut ObjHeader>>()).push(child) };
    }
    // SAFETY: The caller keeps the collection alive, and with it all children.
    unsafe {
        let mut work: Vec<*mut ObjHeader> = vec![value.cast()];
        while let Some(object) = work.pop() {
            assert!((*object).raw_count_word(Ordering::Acquire) < 0, "{name}");
            let desc = (*object).desc();
            if let Some(visit) = desc.visit_strong {
                let payload = object.cast::<u8>().add(desc.payload_offset);
                visit(payload, collect, (&raw mut work).cast());
            }
        }
    }
}

/// A mutex publishes its value after every edit, and an actor its reply. That
/// must visit what is new and not the whole collection.
#[test]
fn publishing_an_edited_collection_visits_only_the_new_elements() {
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();
    // A new row is an array and its string. A new entry also has a key.
    for (name, added) in [
        ("append", 2),
        ("append all", 2),
        ("insert", 2),
        ("set", 2),
        ("remove", 0),
        ("pop", 0),
        ("add entry", 3),
        ("remove entry", 0),
        ("add member", 1),
        ("remove member", 0),
    ] {
        for size in SIZES {
            let visits = visits_of_edits(size, name);
            assert_eq!(visits, EDITS * added, "{name} with {size} entries");
        }
    }
    assert_eq!(snap.delta_live(), 0);
}

/// Other tasks keep old versions while one edits. The owner count of every
/// child must stay atomic, and no version may change.
#[test]
fn readers_on_other_threads_keep_old_versions_during_edits() {
    struct Version(*mut BufferHeader);
    // SAFETY: Every version is published before it is sent, so its counts and
    // those of its children are atomic.
    unsafe impl Send for Version {}

    const TURNS: usize = if cfg!(miri) { 20 } else { 400 };
    const READERS: usize = 3;
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();
    let ops = shared_ops();
    std::thread::scope(|scope| {
        let senders: Vec<_> = (0..READERS)
            .map(|_| {
                let (sender, versions) = std::sync::mpsc::channel::<(usize, Version)>();
                scope.spawn(move || {
                    for (expected, version) in versions {
                        // SAFETY: This thread owns one claim on the version and
                        // one on each string that it reads.
                        unsafe {
                            assert_eq!(rt_array_len(version.0), expected);
                            for index in 0..expected {
                                let mut text = EMPTY_BUFFER_HANDLE;
                                rt_array_get(version.0, index, (&raw mut text).cast());
                                assert_eq!(string_as_str(text), format!("item {index}"));
                                rt_rc_dec(text.cast());
                            }
                            rt_rc_dec(version.0.cast());
                        }
                    }
                });
                sender
            })
            .collect();
        let mut value = EMPTY_BUFFER_HANDLE;
        for index in 0..TURNS {
            let text = string_from_str(&format!("item {index}"));
            // SAFETY: The push consumes this thread's claim on the array. A
            // reader gets its own claim after the publication.
            unsafe {
                value = rt_array_push(value, (&raw const text).cast(), &ops);
                rt_rc_dec(text.cast());
                rt_make_shared(value.cast());
                // Between two versions some edits are in place.
                if index % 4 == 0 {
                    rt_rc_inc(value.cast());
                    let version = (index + 1, Version(value));
                    assert!(senders[index / 4 % READERS].send(version).is_ok());
                }
            }
        }
        // SAFETY: The last claim of this thread.
        unsafe { rt_rc_dec(value.cast()) };
    });
    assert_eq!(snap.delta_live(), 0);
}

fn shared_ops() -> ElemOps {
    ElemOps {
        ownership: ElementOwnership::SHARED_LEAF,
        ..array_elem_ops_rc()
    }
}
