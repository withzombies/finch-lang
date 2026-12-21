use super::*;
use crate::arc::rt_handle::{HandleDesc, new_handle};
use crate::collections::array::{array_elem_ops_copy, array_elem_ops_rc};
use crate::stream::with_internal_scope;
use std::sync::Mutex;

type Log = Arc<Mutex<Vec<i64>>>;

// An open records the source number. Its one close records the negative.
#[derive(Clone)]
struct Probe {
    id: i64,
    log: Log,
    sent: bool,
}

impl Source for Probe {
    fn open(&self, _: &OpenCtx) -> Box<dyn Cursor> {
        self.log.lock().unwrap().push(self.id);
        Box::new(self.clone())
    }
}

impl Cursor for Probe {
    fn next(&mut self) -> Pull {
        if std::mem::replace(&mut self.sent, true) {
            return Pull::Eof;
        }
        Pull::Item(ElemBox::scalar(self.id))
    }

    fn close(&mut self) {
        self.log.lock().unwrap().push(-self.id);
    }
}

fn probe(log: &Log, id: i64) -> SourceRef {
    SourceRef::new(Arc::new(Probe {
        id,
        log: log.clone(),
        sent: false,
    }))
}

fn chain(up: SourceRef, tail: SourceRef) -> SourceRef {
    SourceRef::new(Arc::new(Layer {
        up,
        op: Op::Chain(tail),
    }))
}

#[test]
fn zip_opens_in_order_and_chain_closes_each_input_before_opening_the_next() {
    with_internal_scope(|scope| {
        let log = Log::default();
        let left = chain(probe(&log, 1), chain(probe(&log, 2), probe(&log, 3)));
        let right = chain(chain(probe(&log, 4), probe(&log, 5)), probe(&log, 6));
        let zipped = Layer {
            up: left,
            op: Op::Zip(right, array_elem_ops_copy::<[i64; 2]>(), 8),
        };
        let mut cursor = zipped.open(&OpenCtx {
            scope: scope.clone(),
        });
        drop(zipped);
        assert_eq!(*log.lock().unwrap(), [1, 4]);
        for expected in [[1_i64, 4], [2, 5]] {
            let Pull::Item(pair) = cursor.next() else {
                panic!("missing pair")
            };
            // SAFETY: The zip has two adjacent i64 fields with no padding.
            assert_eq!(unsafe { pair.read_prefix::<[i64; 2]>() }, Some(expected));
        }
        assert_eq!(*log.lock().unwrap(), [1, 4, -1, 2, -4, 5]);
        cursor.close();
        cursor.close();
        assert!(matches!(cursor.next(), Pull::Eof));
        assert_eq!(*log.lock().unwrap(), [1, 4, -1, 2, -4, 5, -2, -5]);
        Ok(())
    })
    .unwrap();
}

#[test]
fn cancellation_releases_pending_zip_and_batch_items_exactly_once() {
    static TRACKED: HandleDesc<Arc<()>> = HandleDesc::new(0x5003_0001);
    let owner = Arc::new(());
    let tracked = || {
        let handle = new_handle(&TRACKED, owner.clone());
        // SAFETY: The box takes the handle's fresh claim with the ARC hooks.
        Some(Pull::Item(unsafe {
            ElemBox::from_owned((&raw const handle).cast(), array_elem_ops_rc())
        }))
    };
    let mut zip = Zip {
        right: 2,
        ops: array_elem_ops_copy::<[usize; 2]>(),
        offset: 8,
        left: None,
        done: false,
    };
    // No pair is built when the second source cancels.
    assert!(matches!(zip.resume(1, tracked()), Action::Request(2)));
    assert_eq!(Arc::strong_count(&owner), 2);
    assert!(matches!(
        zip.resume(1, Some(Pull::Cancel)),
        Action::Emit(Pull::Cancel)
    ));
    assert_eq!(Arc::strong_count(&owner), 1);
    assert!(matches!(zip.resume(1, None), Action::Emit(Pull::Eof)));

    for cancel in [true, false] {
        let mut batch = Batch {
            max: 2,
            ops: array_elem_ops_rc(),
            cyclic: false,
            items: None,
            done: false,
        };
        assert!(matches!(batch.resume(1, tracked()), Action::Request(1)));
        assert_eq!(Arc::strong_count(&owner), 2);
        if cancel {
            assert!(matches!(
                batch.resume(1, Some(Pull::Cancel)),
                Action::Emit(Pull::Cancel)
            ));
        } else {
            let Action::Emit(Pull::Item(last)) = batch.resume(1, Some(Pull::Eof)) else {
                panic!("missing final partial batch");
            };
            assert_eq!(Arc::strong_count(&owner), 2);
            drop(last);
        }
        assert_eq!(Arc::strong_count(&owner), 1);
        assert!(matches!(batch.resume(1, None), Action::Emit(Pull::Eof)));
    }
}
