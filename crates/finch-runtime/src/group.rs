//! A small structured group for borrowed or thread-local Rust futures.

use std::{
    future::{Future, poll_fn},
    pin::Pin,
    task::Poll,
};

type LocalFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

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
    /// Poll each unfinished child at most once per pass. If `T` is a
    /// `Result`, an error occupies its own slot and siblings keep running.
    /// Dropping the pending join drops all unfinished children and any
    /// values already collected.
    pub async fn join(self) -> Vec<T> {
        let mut active: Vec<_> = self.children.into_iter().enumerate().collect();
        let mut done = Vec::with_capacity(active.len());
        poll_fn(|cx| {
            active.retain_mut(|(index, child)| match child.as_mut().poll(cx) {
                Poll::Pending => true,
                Poll::Ready(value) => {
                    done.push((*index, value));
                    false
                }
            });
            if active.is_empty() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
        done.sort_unstable_by_key(|(index, _)| *index);
        done.into_iter().map(|(_, value)| value).collect()
    }
}

impl<T> Default for TaskGroup<'_, T> {
    fn default() -> Self {
        Self::new()
    }
}
