//! Fair concurrent fan-in: `streams.merge(a, b)` and `streams.merge([..])`.
//!
//! One producer task per source pulls into a single-item pending slot (one
//! pending item per source, bounded backpressure). The consumer rotates
//! round-robin among *ready* slots only, so a slow or idle source never blocks
//! delivery from the others (no head-of-line blocking). End-of-stream arrives
//! once every source finished and every slot is empty.

use std::sync::Arc;

use finch_abi::{BufferHeader, ObjHeader};

use crate::collections::array::{ElemOps, array_elem_ops_rc, rt_array_get, rt_array_len};
use crate::stream::elem_box::{ElemBox, read_ops};
use crate::stream::par_stage::{PumpEnd, pump};
use crate::stream::pipe::{Pull, StageCtl, spawn_stage_worker};
use crate::stream::{Cursor, OpenCtx, Source, SourceRef, new_stream, source_of};
use crate::sync::bridge::{WaitResult, WaiterHandle, scheduler_hooks};
use crate::sync::monitor::Monitor;

/// Pure fair-rotation kernel: index of the first ready slot at or after
/// `start` (wrapping), or `None` if no slot is ready.
pub(crate) fn next_ready(n: usize, start: usize, ready: impl Fn(usize) -> bool) -> Option<usize> {
    let first = start.checked_rem(n)?;
    (first..n).chain(0..first).find(|&i| ready(i))
}

// Only the consumer waits on the shared monitor. Each producer owns one
// slot and parks on the generation published with its item.
struct Pending {
    item: ElemBox,
    producer: WaiterHandle,
}

struct MergeState {
    slots: Vec<Option<Pending>>,
    producers: usize,
    rr: usize,
    cancelled: bool,
    closed: bool,
}

impl MergeState {
    fn active(&self) -> bool {
        !self.closed && !self.cancelled
    }

    fn take_ready(&mut self) -> Option<Pending> {
        let i = next_ready(self.slots.len(), self.rr, |i| self.slots[i].is_some())?;
        self.rr = i + 1;
        self.slots[i].take()
    }
}

struct Merge {
    mon: Monitor<MergeState>,
    ctl: Arc<StageCtl>,
}

impl Merge {
    fn new(n: usize) -> Self {
        Self {
            mon: Monitor::new(MergeState {
                slots: (0..n).map(|_| None).collect(),
                producers: n,
                rr: 0,
                cancelled: false,
                closed: false,
            }),
            ctl: StageCtl::new(),
        }
    }

    // Register before the consumer can see the item. A wake before park is
    // remembered, and a late wake after retirement cannot reach another read.
    fn publish(&self, idx: usize, item: ElemBox) -> Option<WaiterHandle> {
        let mut item = Some(item);
        self.mon.update(|st| {
            if !st.active() {
                return None; // Drop the rejected item after unlocking.
            }
            let item = item.take()?;
            let producer = scheduler_hooks().create_waiter();
            st.slots[idx] = Some(Pending { item, producer });
            Some(producer)
        })
    }

    fn wait_for_take(&self, waiter: WaiterHandle) -> bool {
        let hooks = scheduler_hooks();
        let res = hooks.park_waiter(&waiter, true);
        hooks.retire_waiter(&waiter);
        if matches!(res, WaitResult::Interrupted(_)) || hooks.check_interruption().is_some() {
            self.cancel();
            return false;
        }
        // Close or cancellation also wakes the waiter. Only a take on an
        // active cursor gives this producer permission to read again.
        self.mon.with(|st| st.active())
    }

    fn cancel(&self) {
        // The consumer may still drain published values before seeing Cancel.
        // Wake even masked workers and interrupt any upstream pulls in flight.
        let waiters = self.mon.update(|st| {
            if !st.active() {
                return Vec::new();
            }
            st.cancelled = true;
            st.slots.iter().flatten().map(|p| p.producer).collect()
        });
        self.ctl.stop();
        for waiter in waiters {
            scheduler_hooks().wake_waiter(&waiter);
        }
    }
}

struct MergeSource {
    sources: Vec<SourceRef>,
}

struct MergeCursor(Arc<Merge>);

impl Cursor for MergeCursor {
    fn next(&mut self) -> Pull {
        let ready = self.0.mon.wait_until(None, true, |st| {
            if let Some(v) = st.take_ready() {
                return Some(Pull::Item(v));
            }
            if st.cancelled {
                return Some(Pull::Cancel);
            }
            if st.closed || st.producers == 0 {
                return Some(Pull::Eof);
            }
            None
        });
        match ready {
            Ok(Pull::Item(pending)) => {
                scheduler_hooks().wake_waiter(&pending.producer);
                Pull::Item(pending.item)
            }
            Ok(Pull::Eof) => Pull::Eof,
            Ok(Pull::Cancel) => Pull::Cancel,
            Err(_) => {
                self.0.cancel();
                Pull::Cancel
            }
        }
    }

    fn close(&mut self) {
        let dropped = self.0.mon.update(|st| {
            st.closed = true;
            core::mem::take(&mut st.slots)
        });
        self.0.ctl.stop();
        for pending in dropped.into_iter().flatten() {
            scheduler_hooks().wake_waiter(&pending.producer);
        }
    }
}

impl Drop for MergeCursor {
    fn drop(&mut self) {
        self.close();
    }
}

/// One guard per source, including workers cancelled before their first poll.
struct SlotDone(Arc<Merge>);

impl Drop for SlotDone {
    fn drop(&mut self) {
        self.0.mon.update(|st| st.producers -= 1);
    }
}

fn merge_producer(merge: &Merge, idx: usize, up: &SourceRef, ctx: &OpenCtx) {
    if !merge.mon.with(|st| st.active()) {
        return;
    }
    let end = pump(up, ctx, |x| {
        merge
            .publish(idx, x)
            .is_some_and(|w| merge.wait_for_take(w))
    });
    if matches!(end, PumpEnd::Cancel) {
        merge.cancel();
    }
}

impl Source for MergeSource {
    fn depth(&self) -> u32 {
        self.sources.iter().map(|s| s.depth()).max().unwrap_or(0)
    }

    fn open(&self, ctx: &OpenCtx) -> Box<dyn Cursor> {
        let merge = Arc::new(Merge::new(self.sources.len()));
        let depth = self.depth();
        for (idx, up) in self.sources.iter().enumerate() {
            let guard = SlotDone(Arc::clone(&merge));
            let up = up.clone();
            let ctx2 = ctx.clone();
            let spawned = spawn_stage_worker(&ctx.scope, &merge.ctl, depth, move || {
                merge_producer(&guard.0, idx, &up, &ctx2);
            });
            if !spawned {
                merge.cancel();
            }
        }
        Box::new(MergeCursor(merge))
    }
}

/// `streams.merge(left, right)`: concurrent fair fan-in of two streams.
///
/// # Safety
/// `left`/`right` must be null or live streams of `elem_ops` elements.
// KANI: proof_stream_merge_rotation
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_stream_merge_two(
    left: *mut ObjHeader,
    right: *mut ObjHeader,
    elem_ops: *const ElemOps,
) -> *mut ObjHeader {
    // SAFETY: The caller lends a valid ops table and two streams or null.
    // KANI: proof_stream_merge_rotation
    let (left, right) = unsafe {
        read_ops(elem_ops, "rt_stream_merge_two");
        (source_of(left), source_of(right))
    };
    new_stream(Arc::new(MergeSource {
        sources: vec![left, right],
    }))
}

/// `streams.merge(streams)`: concurrent fair fan-in of an `Array<Stream<T>>`.
///
/// # Safety
/// `streams_arr` must be null or a live `Array<Stream<T>>`; `elem_ops` must
/// describe `T`.
// KANI: proof_stream_merge_rotation
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_stream_merge_array(
    streams_arr: *const BufferHeader,
    elem_ops: *const ElemOps,
) -> *mut ObjHeader {
    // SAFETY: Caller guarantees `elem_ops` is valid.
    // KANI: proof_stream_merge_rotation
    let _ = unsafe { read_ops(elem_ops, "rt_stream_merge_array") };
    // SAFETY: Caller guarantees `streams_arr` is null or a live array.
    // KANI: proof_stream_merge_rotation
    let len = unsafe { rt_array_len(streams_arr) };
    let rc_ops = array_elem_ops_rc();
    let mut sources = Vec::with_capacity(len);
    for i in 0..len {
        let mut slot = ElemBox::new_uninit(rc_ops);
        // SAFETY: `i < len` and the slot owns the retained stream claim
        // until we have taken an independent claim for the merged edge.
        // KANI: proof_stream_merge_rotation
        let source = unsafe {
            rt_array_get(streams_arr, i, slot.as_mut_ptr());
            slot.assume_init();
            // Copy the actual pointer, preserving the array element's provenance.
            let handle = slot
                .read_prefix::<*mut ObjHeader>()
                .unwrap_or(core::ptr::null_mut());
            source_of(handle)
        };
        sources.push(source);
        drop(slot);
    }
    new_stream(Arc::new(MergeSource { sources }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::elem_box::I64_OPS;
    use crate::sync::bridge::{CancelMaskGuard, Interruption, ScopeId};

    #[test]
    fn merged_source_keeps_the_array_element_alive() {
        use crate::arc::rt_rc_dec;
        use crate::collections::array::rt_array_push;
        use core::sync::atomic::Ordering::Relaxed;

        let stream = crate::stream::lazy::rt_stream_empty();
        let ops = array_elem_ops_rc();
        // SAFETY: The array copies one live stream handle. Its original
        // owner remains live until both containers release their claims.
        unsafe {
            let array = rt_array_push(core::ptr::null_mut(), (&raw const stream).cast(), &ops);
            let merged = rt_stream_merge_array(array, &I64_OPS);
            rt_rc_dec(array.cast());
            assert_eq!((*stream).strong_count(Relaxed), 2);
            rt_rc_dec(merged);
            assert_eq!((*stream).strong_count(Relaxed), 1);
            rt_rc_dec(stream);
        }
    }

    fn sample(n: i64) -> ElemBox {
        ElemBox::scalar(n)
    }

    // A masked producer needs an explicit wake even when the stage stops.
    fn masked_peer(merge: &Arc<Merge>) -> (WaiterHandle, std::thread::JoinHandle<bool>) {
        let merge = Arc::clone(merge);
        let (tx, rx) = std::sync::mpsc::channel();
        let peer = std::thread::spawn(move || {
            let _mask = CancelMaskGuard::enter();
            let waiter = merge.publish(1, sample(22)).unwrap();
            tx.send(waiter).unwrap();
            merge.wait_for_take(waiter)
        });
        (rx.recv().unwrap(), peer)
    }

    #[test]
    fn take_before_park_wakes_only_its_producer_and_drop_releases_the_other() {
        let merge = Arc::new(Merge::new(2));
        let mut cur = MergeCursor(Arc::clone(&merge));
        let hooks = scheduler_hooks();
        let (other, peer) = masked_peer(&merge);
        let first = merge.publish(0, sample(11)).unwrap();
        // SAFETY: The merge fixture publishes only initialized i64 values.
        assert!(
            matches!(cur.next(), Pull::Item(x) if unsafe { x.read_prefix::<i64>() } == Some(11))
        );
        assert!(hooks.wait_is_pending(other));
        assert!(!hooks.wait_is_pending(first));
        assert!(merge.wait_for_take(first));
        assert!(!hooks.wake_waiter(&first)); // Retired before the next read.
        drop(cur);
        assert!(!hooks.wait_is_pending(other));
        assert!(!peer.join().unwrap());
        assert!(merge.publish(0, sample(33)).is_none());
    }

    #[test]
    fn interrupted_producer_releases_masked_peer_and_preserves_published_items() {
        let merge = Arc::new(Merge::new(2));
        let mut cur = MergeCursor(Arc::clone(&merge));
        let hooks = scheduler_hooks();
        let (other, peer) = masked_peer(&merge);
        let first = merge.publish(0, sample(11)).unwrap();
        let target = ScopeId(37);
        hooks.notify_task_interrupted(first.task_id, Interruption::Targeted(target));
        assert!(!merge.wait_for_take(first));
        assert!(hooks.consume_targeted_interrupt(target));
        assert!(!hooks.wake_waiter(&first));
        assert!(!hooks.wait_is_pending(other));
        assert!(!peer.join().unwrap());
        for expected in [11, 22] {
            // SAFETY: The merge fixture publishes only initialized i64 values.
            assert!(
                matches!(cur.next(), Pull::Item(x) if unsafe { x.read_prefix::<i64>() } == Some(expected))
            );
        }
        assert!(matches!(cur.next(), Pull::Cancel));
    }

    #[test]
    fn rotation_skips_idle_sources_and_wraps() {
        let pick = |slots: &[bool], start| next_ready(slots.len(), start, |i| slots[i]);
        assert_eq!(pick(&[false, true, true], 0), Some(1));
        assert_eq!(pick(&[false, true, true], 2), Some(2));
        assert_eq!(pick(&[true, false, false], 1), Some(0));
        assert_eq!(pick(&[false, false], 0), None);
        assert_eq!(pick(&[], 0), None);
        assert_eq!(pick(&[true, false], usize::MAX), Some(0));
    }
}
