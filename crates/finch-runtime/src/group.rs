//! A small structured group for borrowed or thread-local Rust futures.

use std::{
    future::{Future, poll_fn},
    pin::Pin,
    sync::{Arc, Mutex, Weak},
    task::{Context, Poll, Wake, Waker},
};

type LocalFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

// Keep each result in its original slot, even if children finish in
// reverse order. Both the future and its waker retire on completion.
enum Child<'a, T> {
    Pending(LocalFuture<'a, T>, Waker),
    Done(T),
}

// Only indices and the latest parent waker cross threads. A retained
// child waker can neither own the group nor access its local futures.
struct Ready {
    indices: Vec<usize>,
    waiting: Vec<bool>,
    parent: Option<Waker>,
}

struct ChildWake {
    index: usize,
    ready: Weak<Mutex<Ready>>,
}

impl Wake for ChildWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let Some(ready) = self.ready.upgrade() else {
            return;
        };
        let parent = {
            let mut state = ready.lock().unwrap_or_else(|e| e.into_inner());
            if !std::mem::take(&mut state.waiting[self.index]) {
                return;
            }
            state.indices.push(self.index);
            // One wake covers every notification until the next pass.
            state.parent.take()
        };
        if let Some(parent) = parent {
            parent.wake();
        }
    }
}

/// Run local child futures cooperatively within the caller's Finch task.
///
/// Children can borrow inputs for `'a` and keep local values such as
/// [`Rc`](std::rc::Rc) across polls. They all produce the same output type
/// `T`. Use Finch `par let` when the calls need separate Finch tasks.
///
/// ```no_run
/// use finch_runtime::{TaskGroup, yield_now};
///
/// async fn lengths(text: &str) -> Vec<usize> {
///     let mut group = TaskGroup::new();
///     group.spawn(async {
///         yield_now().await;
///         text.len()
///     });
///     group.spawn(async { text.chars().count() });
///     group.join().await
/// }
///
/// # async fn check() {
/// assert_eq!(lengths("café").await, vec![5, 4]);
/// # }
/// ```
#[must_use = "call join().await to run the group"]
pub struct TaskGroup<'a, T> {
    children: Vec<LocalFuture<'a, T>>,
}

impl<'a, T> TaskGroup<'a, T> {
    /// Create an empty group. Joining it returns an empty vector.
    pub fn new() -> Self {
        Self {
            children: Vec::new(),
        }
    }

    /// Store a child. No polling starts until [`join`](Self::join) is polled.
    pub fn spawn(&mut self, future: impl Future<Output = T> + 'a) {
        self.children.push(Box::pin(future));
    }

    /// Wait for every child and return the values in submission order.
    ///
    /// Await a single child directly. With multiple children, start each
    /// child once, then poll notified children at most once per pass.
    /// If `T` is a `Result`, an error occupies its own slot and siblings
    /// keep running. Dropping the pending join drops unfinished children
    /// and any values already collected.
    pub async fn join(mut self) -> Vec<T> {
        let count = self.children.len();
        if count <= 1 {
            return match self.children.pop() {
                Some(child) => vec![child.await],
                None => Vec::new(),
            };
        }

        // On cancellation, retire the queue before dropping children or
        // outputs whose destructors could notify it.
        let mut children = Vec::with_capacity(count);
        let mut remaining = count;
        let ready = Arc::new(Mutex::new(Ready {
            indices: (0..count).collect(),
            waiting: vec![false; count],
            parent: None,
        }));
        for (index, child) in self.children.into_iter().enumerate() {
            let wake = ChildWake {
                index,
                ready: Arc::downgrade(&ready),
            };
            children.push(Child::Pending(child, Waker::from(Arc::new(wake))));
        }
        // At most one index per child in either batch. Timer and pool
        // threads can enqueue a wake without growing the queue.
        let mut batch = Vec::with_capacity(count);
        poll_fn(|cx| {
            // Install the new parent and snapshot this pass atomically.
            // Clone, drop and invoke arbitrary wakers outside the lock.
            let parent = cx.waker().clone();
            let previous = {
                let mut state = ready.lock().unwrap_or_else(|e| e.into_inner());
                std::mem::swap(&mut batch, &mut state.indices);
                for &index in &batch {
                    state.waiting[index] = matches!(children[index], Child::Pending(..));
                }
                state.parent.replace(parent)
            };
            drop(previous);

            let before = remaining;
            for &index in &batch {
                // A wake during the final poll may already be in the next batch.
                let Child::Pending(child, waker) = &mut children[index] else {
                    continue;
                };
                if let Poll::Ready(value) = child.as_mut().poll(&mut Context::from_waker(waker)) {
                    children[index] = Child::Done(value);
                    remaining -= 1;
                }
            }
            if remaining == 0 {
                return Poll::Ready(());
            }
            if remaining != before {
                let mut state = ready.lock().unwrap_or_else(|e| e.into_inner());
                for &index in &batch {
                    if matches!(children[index], Child::Done(_)) {
                        state.waiting[index] = false;
                    }
                }
            }
            batch.clear();
            Poll::Pending
        })
        .await;
        children
            .into_iter()
            .filter_map(|child| match child {
                Child::Done(value) => Some(value),
                Child::Pending(..) => None,
            })
            .collect()
    }
}

impl<T> Default for TaskGroup<'_, T> {
    fn default() -> Self {
        Self::new()
    }
}
