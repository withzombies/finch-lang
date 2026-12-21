//! A class can own both an edge in a cycle and a weak slot. Visiting only
//! the strong edges misses part of the work in its generated field destructor.

use std::ptr;

use finch_abi::{OBJ_HEADER_SIZE, ObjHeader, TypeDesc, TypeFlags, VisitCallbackFn};
use finch_rt::arc::{
    WeakControlBlock, flush_suspects_current, is_sweeping_current, live_weak_blocks, rt_alloc_obj,
    rt_rc_dec_cyclic, rt_rc_inc, rt_weak_destroy, rt_weak_load, rt_weak_store,
};

#[repr(C)]
struct Fields {
    next: *mut ObjHeader,
    observer: *mut WeakControlBlock,
}

extern "C" fn visit(payload: *mut u8, callback: VisitCallbackFn, ctx: *mut u8) {
    // SAFETY: NODE installs this visitor for a live Fields payload.
    callback(unsafe { (*payload.cast::<Fields>()).next }, ctx);
}

extern "C" fn destroy(payload: *mut u8) {
    // SAFETY: NODE owns each of these claims exactly once. The group holds
    // teardown references to the strong targets until every field is gone.
    unsafe {
        let fields = payload.cast::<Fields>();
        rt_weak_destroy(&raw mut (*fields).observer);
        rt_rc_dec_cyclic((*fields).next);
    }
}

static NODE: TypeDesc = TypeDesc {
    type_id: 0xCA_1101,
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
fn retired_ring_releases_its_own_weak_slots_and_invalidates_outside_observers() {
    let baseline = live_weak_blocks();
    // SAFETY: Each node begins with one local claim. Each strong edge adds
    // one. Both observers in the ring and one outside own weak claims only.
    unsafe {
        let a = rt_alloc_obj(&NODE);
        let b = rt_alloc_obj(&NODE);
        for (from, to) in [(a, b), (b, a)] {
            let fields = from.cast::<u8>().add(OBJ_HEADER_SIZE).cast::<Fields>();
            rt_rc_inc(to);
            fields.write(Fields {
                next: to,
                observer: ptr::null_mut(),
            });
            rt_weak_store(&raw mut (*fields).observer, to);
        }
        let mut observer = ptr::null_mut();
        rt_weak_store(&raw mut observer, a);

        rt_rc_dec_cyclic(a);
        assert_eq!(flush_suspects_current(), 0, "b still owns the ring");
        let held = rt_weak_load(&raw mut observer);
        assert_eq!(held, a);
        rt_rc_dec_cyclic(held);
        rt_rc_dec_cyclic(b);
        assert_eq!(flush_suspects_current(), 2);
        assert!(rt_weak_load(&raw mut observer).is_null());
        assert!(!is_sweeping_current());
        rt_weak_destroy(&raw mut observer);
        assert_eq!(
            live_weak_blocks(),
            baseline,
            "the dead ring retained weak slots"
        );
    }
}
#[cfg(not(miri))]
#[test]
fn pinned_tasks_never_flush_a_parked_neighbours_cycles() {
    use finch_rt::arc::suspect_count_current;
    use finch_rt::sched::{
        Runtime, RuntimeConfig, TaskTerminal, current_worker_index, yield_current_task,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    static RELEASES: AtomicUsize = AtomicUsize::new(0);
    extern "C" fn count_release(payload: *mut u8) {
        destroy(payload);
        RELEASES.fetch_add(1, Ordering::SeqCst);
    }
    static RING: TypeDesc = TypeDesc {
        type_id: 0xCA_1102,
        destroy_fields: Some(count_release),
        ..NODE
    };

    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        max_spare_workers: 0,
        ..RuntimeConfig::default()
    })
    .unwrap();
    let (ready, waiting) = mpsc::channel();
    let resume = Arc::new(AtomicBool::new(false));
    let allowed = Arc::clone(&resume);
    let owner = rt
        .spawn(move || {
            // SAFETY: The initial local claim and one self edge keep the
            // node alive until the owner relinquishes both to the collector.
            unsafe {
                let node = rt_alloc_obj(&RING);
                rt_rc_inc(node);
                let fields = node.cast::<u8>().add(OBJ_HEADER_SIZE).cast::<Fields>();
                fields.write(Fields {
                    next: node,
                    observer: ptr::null_mut(),
                });
                rt_rc_dec_cyclic(node);
            }
            ready.send(current_worker_index()).unwrap();
            while !allowed.load(Ordering::Acquire) {
                yield_current_task();
            }
            assert_eq!(suspect_count_current(), 1);
            assert_eq!(RELEASES.load(Ordering::SeqCst), 0);
            // The only pending candidate is below threshold at task exit.
        })
        .unwrap();
    let worker = waiting.recv_timeout(Duration::from_secs(5)).unwrap();
    let neighbour = rt
        .spawn(move || {
            assert_eq!(current_worker_index(), worker);
            assert_eq!(suspect_count_current(), 0);
            // SAFETY: This task has no local candidates.
            assert_eq!(unsafe { flush_suspects_current() }, 0);
        })
        .unwrap();
    let other = neighbour.join_blocking();
    resume.store(true, Ordering::Release);
    let finished = owner.join_blocking();
    rt.shutdown();
    assert_eq!(other, TaskTerminal::Completed);
    assert_eq!(finished, TaskTerminal::Completed);
    assert_eq!(RELEASES.load(Ordering::SeqCst), 1);
}
#[test]
#[cfg(not(miri))]
fn growing_a_rooted_chain_takes_linear_tracing_work() {
    use finch_rt::arc::{collect_cycles_current, with_current_suspects};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static VISITS: AtomicUsize = AtomicUsize::new(0);
    extern "C" fn count_visit(payload: *mut u8, callback: VisitCallbackFn, ctx: *mut u8) {
        VISITS.fetch_add(1, Ordering::Relaxed);
        visit(payload, callback, ctx);
    }
    static CHAIN: TypeDesc = TypeDesc {
        visit_strong: Some(count_visit),
        ..NODE
    };
    const N: usize = 4096;
    // SAFETY: One root owns an increasingly long chain. Each old head
    // loses its original claim after the new link has retained it.
    unsafe {
        let mut head = ptr::null_mut();
        for _ in 0..N {
            let node = rt_alloc_obj(&CHAIN);
            let fields = node.cast::<u8>().add(OBJ_HEADER_SIZE).cast::<Fields>();
            rt_rc_inc(head);
            fields.write(Fields {
                next: head,
                observer: ptr::null_mut(),
            });
            rt_rc_dec_cyclic(head);
            head = node;
            if with_current_suspects(|list| list.should_collect()) {
                assert_eq!(collect_cycles_current(), 0);
            }
        }
        assert_eq!(flush_suspects_current(), 0);
        rt_rc_dec_cyclic(head);
        assert_eq!(flush_suspects_current(), 0);
    }
    // Assert work, independent of processor speed or allocator timing.
    let visited = VISITS.load(Ordering::Relaxed);
    assert!(
        (N - 1..=8 * N).contains(&visited),
        "visited {visited} nodes"
    );
}
