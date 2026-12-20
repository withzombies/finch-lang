//! Crossterm keeps the waker from the first poll while its helper thread
//! waits for a key. A job may refresh the screen many times during that
//! wait. Forward the eventual key to whichever Finch read is current.

use futures_core::Stream;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

#[derive(Default)]
struct KeyboardWake(Mutex<Option<Waker>>);

impl KeyboardWake {
    fn replace(&self, reader: Option<Waker>) -> Option<Waker> {
        let mut slot = self.0.lock().unwrap_or_else(|p| p.into_inner());
        std::mem::replace(&mut *slot, reader)
    }
}

impl Wake for KeyboardWake {
    fn wake(self: Arc<Self>) {
        if let Some(reader) = self.replace(None) {
            reader.wake();
        }
    }
}

#[derive(Default)]
pub(super) struct Keyboard<S> {
    inner: S,
    signal: Arc<KeyboardWake>,
}

impl<S> Keyboard<S> {
    // A refresh ends this read but leaves the same keyboard worker alive.
    pub(super) fn unregister(&self) {
        self.signal.replace(None);
    }
}

impl<S> Drop for Keyboard<S> {
    fn drop(&mut self) {
        self.unregister();
    }
}

impl<S: Stream + Unpin> Stream for Keyboard<S> {
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.signal.replace(Some(cx.waker().clone()));
        let stable = Waker::from(self.signal.clone());
        let next = Pin::new(&mut self.inner).poll_next(&mut Context::from_waker(&stable));
        if next.is_ready() {
            self.unregister();
        }
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Count(AtomicUsize);

    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    // Match the event stream's one-outstanding-read behavior. Subsequent
    // polls will not replace the original waker until a key arrives.
    #[derive(Default)]
    struct PendingKey(Option<Waker>);

    impl Stream for PendingKey {
        type Item = ();
        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<()>> {
            self.0.get_or_insert_with(|| cx.waker().clone());
            Poll::Pending
        }
    }

    #[test]
    fn a_pending_key_wakes_the_latest_prompt_after_a_refresh() {
        let mut keys = Keyboard::<PendingKey>::default();
        let old = Arc::new(Count::default());
        let current = Arc::new(Count::default());
        let poll = |keys: &mut Keyboard<PendingKey>, reader: &Arc<Count>| {
            let waker = Waker::from(reader.clone());
            assert!(
                Pin::new(keys)
                    .poll_next(&mut Context::from_waker(&waker))
                    .is_pending()
            );
        };
        for _ in 0..32 {
            poll(&mut keys, &old);
            keys.unregister();
            assert_eq!(Arc::strong_count(&old), 1);
        }
        poll(&mut keys, &current);
        assert!(keys.inner.0.is_some());
        if let Some(original) = keys.inner.0.take() {
            original.wake();
        }
        assert_eq!(old.0.load(Ordering::SeqCst), 0);
        assert_eq!(current.0.load(Ordering::SeqCst), 1);
        poll(&mut keys, &current);
        let late = keys.inner.0.take();
        drop(keys);
        if let Some(waker) = late {
            waker.wake();
        }
        assert_eq!(Arc::strong_count(&current), 1);
        assert_eq!(current.0.load(Ordering::SeqCst), 1);
    }
}
