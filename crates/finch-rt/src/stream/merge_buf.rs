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
use crate::sync::monitor::Monitor;

/// Pure fair-rotation kernel: index of the first ready slot at or after
/// `start` (wrapping), or `None` if no slot is ready.
pub(crate) fn next_ready(ready: &[bool], start: usize) -> Option<usize> {
    let n = ready.len();
    (0..n).map(|k| (start % n + k) % n).find(|&i| ready[i])
}

struct MergeState {
    slots: Vec<Option<ElemBox>>,
    done: Vec<bool>,
    rr: usize,
    cancelled: bool,
    closed: bool,
}

impl MergeState {
    fn take_ready(&mut self) -> Option<ElemBox> {
        let ready: Vec<bool> = self.slots.iter().map(Option::is_some).collect();
        let i = next_ready(&ready, self.rr)?;
        self.rr = (i + 1) % self.slots.len().max(1);
        self.slots[i].take()
    }
}

struct MergeSource {
    sources: Vec<SourceRef>,
}

struct MergeCursor {
    mon: Arc<Monitor<MergeState>>,
    ctl: Arc<StageCtl>,
}

impl Cursor for MergeCursor {
    fn next(&mut self) -> Pull {
        self.mon
            .wait_until(None, true, |st| {
                if let Some(v) = st.take_ready() {
                    return Some(Pull::Item(v));
                }
                if st.cancelled {
                    return Some(Pull::Cancel);
                }
                if st.closed || st.done.iter().all(|d| *d) {
                    return Some(Pull::Eof);
                }
                None
            })
            .unwrap_or(Pull::Cancel)
    }

    fn close(&mut self) {
        self.ctl.stop();
        let dropped = self.mon.update(|st| {
            st.closed = true;
            st.slots
                .iter_mut()
                .filter_map(Option::take)
                .collect::<Vec<_>>()
        });
        drop(dropped);
    }
}

impl Drop for MergeCursor {
    fn drop(&mut self) {
        self.close();
    }
}

struct SlotDone {
    mon: Arc<Monitor<MergeState>>,
    idx: usize,
}

impl Drop for SlotDone {
    fn drop(&mut self) {
        let idx = self.idx;
        self.mon.update(|st| st.done[idx] = true);
    }
}

fn merge_producer(mon: &Arc<Monitor<MergeState>>, idx: usize, up: &SourceRef, ctx: &OpenCtx) {
    let end = pump(up, ctx, |x| {
        let mut item = Some(x);
        let r = mon.wait_until(None, true, |st| {
            if st.closed {
                return Some(false);
            }
            if st.slots[idx].is_none() {
                st.slots[idx] = item.take();
                return Some(true);
            }
            None
        });
        drop(item);
        matches!(r, Ok(true))
    });
    if matches!(end, PumpEnd::Cancel) {
        mon.update(|st| st.cancelled = true);
    }
}

impl Source for MergeSource {
    fn depth(&self) -> u32 {
        self.sources.iter().map(|s| s.depth()).max().unwrap_or(0)
    }

    fn open(&self, ctx: &OpenCtx) -> Box<dyn Cursor> {
        let n = self.sources.len();
        let mon = Arc::new(Monitor::new(MergeState {
            slots: (0..n).map(|_| None).collect(),
            done: vec![false; n],
            rr: 0,
            cancelled: false,
            closed: false,
        }));
        let ctl = StageCtl::new();
        let depth = self.depth();
        for (idx, up) in self.sources.iter().enumerate() {
            let guard = SlotDone {
                mon: Arc::clone(&mon),
                idx,
            };
            let m = Arc::clone(&mon);
            let up = Arc::clone(up);
            let ctx2 = ctx.clone();
            let spawned = spawn_stage_worker(&ctx.scope, &ctl, depth, move || {
                let _guard = guard;
                merge_producer(&m, idx, &up, &ctx2);
            });
            if !spawned {
                mon.update(|st| st.cancelled = true);
            }
        }
        Box::new(MergeCursor { mon, ctl })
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
    // SAFETY: Caller guarantees `elem_ops` is valid.
    // KANI: proof_stream_merge_rotation
    let _ = unsafe { read_ops(elem_ops, "rt_stream_merge_two") };
    new_stream(Arc::new(MergeSource {
        sources: vec![source_of(left), source_of(right)],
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
        // SAFETY: `i < len`; `slot` fits one stream handle (retained copy).
        // KANI: proof_stream_merge_rotation
        unsafe {
            rt_array_get(streams_arr, i, slot.as_mut_ptr());
            slot.assume_init();
        }
        let handle = slot.read_pod::<usize>().unwrap_or(0) as *mut ObjHeader;
        sources.push(source_of(handle));
        drop(slot);
    }
    new_stream(Arc::new(MergeSource { sources }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_skips_idle_sources_and_wraps() {
        assert_eq!(next_ready(&[false, true, true], 0), Some(1));
        assert_eq!(next_ready(&[false, true, true], 2), Some(2));
        assert_eq!(next_ready(&[true, false, false], 1), Some(0));
        assert_eq!(next_ready(&[false, false], 0), None);
        assert_eq!(next_ready(&[], 0), None);
        assert_eq!(next_ready(&[true, false], usize::MAX), Some(0));
    }
}
