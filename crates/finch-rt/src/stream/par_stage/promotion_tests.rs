//! A value that crosses to another task must have atomic counts by then. Each
//! test watches one crossing, because a later one would hide the omission.

#![cfg(test)]

use super::*;
use crate::collections::array::array_elem_ops_rc;
use crate::collections::string::string_from_str;
use crate::sync::bridge::run_in_fresh_task;
use finch_abi::OUTCOME_HEADER_SIZE;
use std::sync::atomic::Ordering::Relaxed;

fn local_string(text: &str) -> *mut ObjHeader {
    let string = string_from_str(text).cast::<ObjHeader>();
    // SAFETY: The new string is live.
    assert!(!unsafe { (*string).is_shared(Relaxed) });
    string
}

fn local_item(text: &str) -> ElemBox {
    let string = local_string(text);
    // SAFETY: The box adopts the only claim on the string.
    unsafe { ElemBox::from_owned((&raw const string).cast(), array_elem_ops_rc()) }
}

fn is_shared(item: &ElemBox) -> bool {
    // SAFETY: Every item in this file holds one live string.
    unsafe {
        item.read_prefix::<*mut ObjHeader>()
            .is_some_and(|string| (*string).is_shared(Relaxed))
    }
}

/// Yields one string that only the producer has seen.
struct OneString;
struct OneStringCursor(bool);

impl Source for OneString {
    fn open(&self, _: &OpenCtx) -> Box<dyn Cursor> {
        Box::new(OneStringCursor(false))
    }
}

impl Cursor for OneStringCursor {
    fn next(&mut self) -> Pull {
        if std::mem::replace(&mut self.0, true) {
            Pull::Eof
        } else {
            Pull::Item(local_item("item"))
        }
    }

    fn close(&mut self) {}
}

fn source() -> SourceRef {
    SourceRef::new(Arc::new(OneString))
}

#[test]
fn a_producer_shares_an_item_before_the_sink_gets_it() {
    run_in_fresh_task(|_| {
        let seen = with_internal_scope(|scope| {
            let ctx = OpenCtx {
                scope: Arc::clone(scope),
            };
            let mut seen = Vec::new();
            pump(&source(), &ctx, |item| {
                seen.push(is_shared(&item));
                true
            });
            Ok(seen)
        });
        assert_eq!(seen, Ok(vec![true]));
    });
}

/// Returns a new local string. It is "shared" if the argument was.
unsafe extern "C" fn describe(out: *mut u8, _: *mut u8, arg: *mut u8) -> u8 {
    // SAFETY: The argument slot owns one string. The outcome has room for one.
    unsafe {
        let item = ElemBox::from_owned(arg, array_elem_ops_rc());
        let text = if is_shared(&item) { "shared" } else { "local" };
        out.add(OUTCOME_HEADER_SIZE)
            .cast::<*mut ObjHeader>()
            .write(local_string(text));
    }
    CallStatus::Ok.as_u8()
}

#[test]
fn a_parallel_map_shares_its_input_and_its_result() {
    run_in_fresh_task(|_| {
        for ordered in [false, true] {
            let seen = with_internal_scope(|scope| {
                // SAFETY: The unary thunk has no environment.
                let f = unsafe {
                    Closure::<RtUnaryThunk>::capture(Some(describe), core::ptr::null_mut())
                };
                let map = ParMapSource {
                    up: source(),
                    f: Arc::new(f.ok_or(())?),
                    limit: 2,
                    max_in_flight: 2,
                    ordered,
                    out_ops: array_elem_ops_rc(),
                    pool: None,
                    depth: 1,
                };
                let mut cursor = map.open(&OpenCtx {
                    scope: Arc::clone(scope),
                });
                let Pull::Item(result) = cursor.next() else {
                    return Err(());
                };
                // SAFETY: The result is one live string.
                let length = unsafe {
                    let string = result.read_prefix::<*mut ObjHeader>().ok_or(())?;
                    finch_abi::buffer_len(string.cast())
                };
                Ok((length == "shared".len(), is_shared(&result)))
            });
            assert_eq!(
                seen,
                Ok((true, true)),
                "input and result, ordered: {ordered}"
            );
        }
    });
}

unsafe extern "C" fn identity(out: *mut u8, _: *mut u8) -> u8 {
    // SAFETY: The outcome has room for one string.
    unsafe {
        out.add(OUTCOME_HEADER_SIZE)
            .cast::<*mut ObjHeader>()
            .write(local_string("total"));
    }
    CallStatus::Ok.as_u8()
}

/// Drops the item and returns the accumulator as it is.
unsafe extern "C" fn keep_total(out: *mut u8, _: *mut u8, total: *mut u8, item: *mut u8) -> u8 {
    // SAFETY: Both slots own one string, and the outcome has room for one.
    unsafe {
        drop(ElemBox::from_owned(item, array_elem_ops_rc()));
        ElemBox::from_owned(total, array_elem_ops_rc()).move_into(out.add(OUTCOME_HEADER_SIZE));
    }
    CallStatus::Ok.as_u8()
}

#[test]
fn a_reduction_worker_shares_its_total() {
    run_in_fresh_task(|_| {
        let none = core::ptr::null_mut();
        // SAFETY: The thunks have no environment. One item gives one total,
        // so there is nothing to merge.
        let reducer = unsafe {
            Reducer::capture(
                (Some(identity), none),
                (Some(keep_total), none),
                (Some(keep_total), none),
                array_elem_ops_rc(),
            )
        };
        let total = reducer.map(|reducer| stream_reduce(source(), 1, Arc::new(reducer)));
        assert!(matches!(total, Some(Ok(total)) if is_shared(&total)));
    });
}
