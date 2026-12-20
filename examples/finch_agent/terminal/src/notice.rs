//! A completion can race a keystroke, the start of a read, or cancellation.
//! The queue of actual messages belongs to Finch. One pending bit suffices
//! here because the foreground drains that whole queue on each notification.

use super::{Event, Stream};
use std::io;
use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Poll, Waker};

#[derive(Default)]
pub(super) struct Signal {
    pending: bool,
    reader: Option<Waker>,
}

pub(super) type Shared = std::sync::Arc<Mutex<Signal>>;

pub(super) fn notify(shared: &Shared) {
    let reader = {
        let mut signal = shared.lock().unwrap_or_else(|p| p.into_inner());
        signal.pending = true;
        signal.reader.take()
    };
    // Never call the scheduler while holding the signal lock.
    if let Some(reader) = reader {
        reader.wake();
    }
}

pub(super) enum Input {
    Key(Event),
    Refresh,
}

/// Only one prompt can borrow Screen mutably. Unregister its waker on
/// every exit, including when Finch cancels a pending Rust future.
struct Reader<'a>(&'a Shared);

impl Drop for Reader<'_> {
    fn drop(&mut self) {
        let mut signal = self.0.lock().unwrap_or_else(|p| p.into_inner());
        signal.reader = None;
    }
}

pub(super) async fn read_or_refresh(
    shared: &Shared,
    events: &mut (impl Stream<Item = io::Result<Event>> + Unpin),
) -> Option<io::Result<Input>> {
    let _reader = Reader(shared);
    std::future::poll_fn(|cx| {
        {
            let mut signal = shared.lock().unwrap_or_else(|p| p.into_inner());
            if std::mem::take(&mut signal.pending) {
                return Poll::Ready(Some(Ok(Input::Refresh)));
            }
            signal.reader = Some(cx.waker().clone());
        }
        Pin::new(&mut *events)
            .poll_next(cx)
            .map(|next| next.map(|event| event.map(Input::Key)))
    })
    .await
}
