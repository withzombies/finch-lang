//! Lists and dictionaries that a program names as constants. The first use
//! builds one, and everybody reads the same object from then on.

use core::sync::atomic::{AtomicPtr, Ordering};

use finch_abi::{ObjHeader, UNCOUNTED};

use super::cycles::collect_child_edge;
use super::header::{rt_make_shared, rt_rc_dec};

/// Puts a new constant into its slot, so that nobody counts it any more. If
/// another task was faster, this one goes away, and both are equal.
///
/// # Safety
/// `slot` starts null, only this function writes to it, and it lasts as long
/// as the program. The caller passes one claim on `made`. Only this task can
/// reach the objects in it, apart from other constants.
#[runtime(takes(1))]
#[unsafe(no_mangle)]
// KANI: proof_constant_publication
pub unsafe extern "C" fn rt_constant_keep(slot: *const AtomicPtr<ObjHeader>, made: *mut ObjHeader) {
    if made.is_null() {
        return;
    }
    // SAFETY: The caller holds the only claim on this graph from outside. It
    // stays alive until the claim ends below, and each object is listed once,
    // because a listed one is marked.
    // KANI: proof_constant_publication
    unsafe {
        rt_make_shared(made);
        let mut counts = Vec::new();
        let mut work = vec![made];
        while let Some(obj) = work.pop() {
            let header = &*obj;
            let count = header.count.load(Ordering::Relaxed);
            if count == UNCOUNTED {
                continue;
            }
            header.count.store(UNCOUNTED, Ordering::Relaxed);
            counts.push((obj, count));
            let desc = header.desc();
            if let Some(visit) = desc.visit_strong {
                let payload = obj.cast::<u8>().add(desc.payload_offset);
                visit(payload, collect_child_edge, (&raw mut work).cast());
            }
        }
        let empty = core::ptr::null_mut::<ObjHeader>();
        // Release publishes the contents to the task that reads the slot.
        if (*slot)
            .compare_exchange(empty, made, Ordering::Release, Ordering::Relaxed)
            .is_err()
        {
            for (obj, count) in counts {
                (*obj).count.store(count, Ordering::Relaxed);
            }
            rt_rc_dec(made);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collections::array::{array_elem_ops_rc, rt_array_new, rt_array_push};
    use crate::collections::string::string_from_str;
    use std::sync::Barrier;

    /// A list with two texts, the second one twice.
    fn list() -> *mut ObjHeader {
        let ops = array_elem_ops_rc();
        let [one, two] = ["one", "two"].map(string_from_str);
        // SAFETY: The list retains each text, and the claims of this function
        // on them end here.
        unsafe {
            let mut list = rt_array_new(3, &ops);
            for text in [&one, &two, &two] {
                list = rt_array_push(list, core::ptr::from_ref(text).cast(), &ops);
            }
            rt_rc_dec(one.cast());
            rt_rc_dec(two.cast());
            list.cast()
        }
    }

    static SLOT: AtomicPtr<ObjHeader> = AtomicPtr::new(core::ptr::null_mut());

    #[test]
    fn many_tasks_make_one_constant() {
        let start = Barrier::new(4);
        let seen: Vec<usize> = std::thread::scope(|scope| {
            let task = || {
                start.wait();
                // SAFETY: Each thread passes its own new list to one slot.
                unsafe { rt_constant_keep(&SLOT, list()) };
                let kept = SLOT.load(Ordering::Acquire);
                // SAFETY: The slot keeps the object for good.
                unsafe {
                    assert!((*kept).is_uncounted());
                    crate::arc::header::rt_rc_inc(kept);
                    rt_rc_dec(kept);
                    rt_rc_dec(kept);
                    assert!((*kept).is_uncounted());
                }
                kept.addr()
            };
            let all: Vec<_> = (0..4).map(|_| scope.spawn(task)).collect();
            all.into_iter().map(|one| one.join().unwrap()).collect()
        });
        assert!(seen.iter().all(|one| *one == seen[0]));
    }
}
