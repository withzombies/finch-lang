//! The storage of a secret array is overwritten before it goes back to the
//! allocator. The allocator of this test looks at a watched range while it
//! still owns the block, so no freed memory is ever read.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use finch_abi::{BufferHeader, OBJ_HEADER_SIZE, ObjHeader, TypeDesc, TypeFlags, VisitCallbackFn};
use finch_rt::arc::header::{rt_make_shared, rt_rc_dec, rt_rc_inc};
use finch_rt::arc::{flush_suspects_current, rt_alloc_obj, rt_rc_dec_cyclic};
use finch_rt::batteries::rt_mem_secret_bytes;
use finch_rt::collections::array::{
    array_elem_ops_copy, rt_array_data_ptr, rt_array_len, rt_array_new, rt_array_push,
    rt_array_set, rt_array_slice,
};

/// The address and length of the watched bytes. The address is zero if there
/// are none.
static ADDRESS: AtomicUsize = AtomicUsize::new(0);
static LENGTH: AtomicUsize = AtomicUsize::new(0);
/// How many watched bytes were not zero when their block was freed.
static LEFT: AtomicUsize = AtomicUsize::new(usize::MAX);
/// The allocator is shared, so one test runs at a time.
static TURN: Mutex<()> = Mutex::new(());

struct Watching;

// SAFETY: Every request goes to the system allocator unchanged.
unsafe impl GlobalAlloc for Watching {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: The caller's layout is passed on.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        let watched = ADDRESS.load(Ordering::Acquire);
        if watched >= block.addr() && watched < block.addr() + layout.size() {
            ADDRESS.store(0, Ordering::Release);
            let mut left = 0;
            for i in 0..LENGTH.load(Ordering::Acquire) {
                // SAFETY: The watched bytes are initialized elements of this
                // block, which is still allocated.
                left += usize::from(unsafe { *block.add(watched - block.addr() + i) } != 0);
            }
            LEFT.store(left, Ordering::Release);
        }
        // SAFETY: The caller gives up the block with its layout.
        unsafe { System.dealloc(block, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Watching = Watching;

const SECRET: &[u8] = b"top-secret-key-0123456789";

fn array(bytes: &[u8]) -> *mut BufferHeader {
    let ops = array_elem_ops_copy::<u8>();
    // SAFETY: Each push takes the only claim and returns the new one.
    unsafe {
        let mut array = rt_array_new(bytes.len(), &ops);
        for byte in bytes {
            array = rt_array_push(array, byte, &ops);
        }
        array
    }
}

fn secret(array: *mut BufferHeader) -> *mut BufferHeader {
    // SAFETY: Every test passes a live byte array that only it can reach.
    unsafe { rt_mem_secret_bytes(array.cast::<ObjHeader>()).cast() }
}

fn bytes(array: *mut BufferHeader) -> Vec<u8> {
    // SAFETY: The test holds a claim on this byte array.
    unsafe { std::slice::from_raw_parts(rt_array_data_ptr(array), rt_array_len(array)).to_vec() }
}

fn release(array: *mut BufferHeader) {
    // SAFETY: The test gives up one of its claims.
    unsafe { rt_rc_dec(array.cast()) }
}

/// Releases the last claim and returns how many bytes were still there.
fn left_after(array: *mut BufferHeader) -> usize {
    LEFT.store(usize::MAX, Ordering::Release);
    // SAFETY: The array is live until the release below.
    unsafe {
        LENGTH.store(rt_array_len(array), Ordering::Release);
        ADDRESS.store(rt_array_data_ptr(array).addr(), Ordering::Release);
    }
    release(array);
    assert_eq!(
        ADDRESS.load(Ordering::Acquire),
        0,
        "the block was not freed"
    );
    LEFT.load(Ordering::Acquire)
}

#[test]
fn the_last_release_overwrites_a_secret_and_nothing_else() {
    let _turn = TURN.lock().unwrap();
    assert_eq!(left_after(array(SECRET)), SECRET.len(), "an ordinary array");

    let given = array(SECRET);
    let marked = secret(given);
    assert_eq!(marked, given, "an array with one owner is not copied");
    release(given);
    assert_eq!(bytes(marked), SECRET);
    assert_eq!(left_after(marked), 0);
}

#[test]
fn another_owner_keeps_its_array() {
    let _turn = TURN.lock().unwrap();
    let given = array(SECRET);
    // SAFETY: The array is live.
    unsafe { rt_rc_inc(given.cast()) };
    let copy = secret(given);
    assert_ne!(copy, given);
    assert_eq!(left_after(copy), 0);
    release(given);
    assert_eq!(bytes(given), SECRET);
    assert_eq!(
        left_after(given),
        SECRET.len(),
        "the caller's array is ordinary"
    );

    // An exposed array outlives the object that gave it away.
    let owner = array(SECRET);
    let exposed = secret(owner);
    release(owner);
    assert_eq!(bytes(exposed), SECRET);
    assert_eq!(left_after(exposed), 0);
}

#[test]
fn edited_and_sliced_copies_are_overwritten_too() {
    let _turn = TURN.lock().unwrap();
    let given = array(SECRET);
    let marked = secret(given);
    // SAFETY: Both claims belong to the test. The edit takes one of them.
    let (edited, part) = unsafe {
        let part = rt_array_slice(marked, 4, 10);
        (rt_array_set(given, 0, b"T".as_ptr()), part)
    };
    assert_ne!(edited, marked);
    assert_eq!(bytes(part), b"secret");
    assert_eq!(left_after(part), 0);
    assert_eq!(left_after(edited), 0);
    assert_eq!(bytes(marked), SECRET);
    assert_eq!(left_after(marked), 0);
}

#[test]
fn a_release_on_another_thread_overwrites_the_secret() {
    let _turn = TURN.lock().unwrap();
    let given = array(SECRET);
    let marked = secret(given);
    release(given);
    // SAFETY: The array is live and only this thread can reach it.
    unsafe { rt_make_shared(marked.cast()) };
    struct Moved(*mut BufferHeader);
    // SAFETY: The array is shareable, and its only claim moves.
    unsafe impl Send for Moved {}
    let moved = Moved(marked);
    let left = std::thread::spawn(move || {
        let moved = moved;
        left_after(moved.0)
    });
    assert_eq!(left.join().unwrap(), 0);
}

/// A node with a link that can form a cycle, and a secret.
#[repr(C)]
struct Fields {
    next: *mut ObjHeader,
    secret: *mut ObjHeader,
}

extern "C" fn visit(payload: *mut u8, callback: VisitCallbackFn, ctx: *mut u8) {
    // SAFETY: The descriptor installs this visitor for live fields.
    let fields = unsafe { payload.cast::<Fields>().read() };
    callback(fields.next, ctx);
    if !fields.secret.is_null() {
        callback(fields.secret, ctx);
    }
}

extern "C" fn destroy(payload: *mut u8) {
    // SAFETY: The node owns each claim once.
    unsafe {
        let fields = payload.cast::<Fields>().read();
        rt_rc_dec_cyclic(fields.next);
        rt_rc_dec(fields.secret);
    }
}

static NODE: TypeDesc = TypeDesc {
    type_id: 0x5EC_2E7,
    size: OBJ_HEADER_SIZE + size_of::<Fields>(),
    align: 8,
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::IS_CLASS
        .union(TypeFlags::CAN_CYCLE)
        .union(TypeFlags::REACHES_CYCLE),
    drop_hook: None,
    destroy_fields: Some(destroy),
    visit_strong: Some(visit),
    promote_children: None,
};

#[test]
fn a_dead_cycle_overwrites_its_secret() {
    let _turn = TURN.lock().unwrap();
    let given = array(SECRET);
    let marked = secret(given);
    release(given);
    // SAFETY: The node owns the secret and one claim on itself. The test gives
    // up the only other claim.
    unsafe {
        let node = rt_alloc_obj(&NODE);
        rt_rc_inc(node);
        node.cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<Fields>()
            .write(Fields {
                next: node,
                secret: marked.cast(),
            });
        LEFT.store(usize::MAX, Ordering::Release);
        LENGTH.store(SECRET.len(), Ordering::Release);
        ADDRESS.store(rt_array_data_ptr(marked).addr(), Ordering::Release);
        rt_rc_dec_cyclic(node);
        assert!(flush_suspects_current() > 0);
    }
    assert_eq!(LEFT.load(Ordering::Acquire), 0);
}
